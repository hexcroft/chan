// @vitest-environment jsdom

// Bound-canvas tests for SceneSession narrow post-wake reconnection, mobile
// transport replacement, and what a close reads of a session and waits on.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import "../api/desktop";
import { setSocketFactory } from "../api/transport";
import {
  acquireSceneSession,
  releaseSceneSession,
  resetSceneSyncForTests,
  sceneSessionForClose,
  type SceneCanvasBinding,
  type WireAppState,
  type WireElement,
} from "./sceneSync.svelte";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { WAKE_GAP_MS, WAKE_PROBE_MS } from "../wakeGap";

class FakeSocket {
  url: string;
  readyState = 0;
  sent: string[] = [];
  closedByClient = false;
  onopen: (() => void) | null = null;
  onmessage: ((e: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;

  constructor(url: string) {
    this.url = url;
    sockets.push(this);
  }

  send(s: string): void {
    this.sent.push(s);
  }

  close(): void {
    this.closedByClient = true;
    this.readyState = 3;
  }

  open(): void {
    this.readyState = 1;
    this.onopen?.();
  }

  frame(f: unknown): void {
    this.onmessage?.({ data: JSON.stringify(f) });
  }

  drop(): void {
    this.readyState = 3;
    this.onclose?.();
  }

  frames(type?: string): Record<string, unknown>[] {
    const all = this.sent.map((s) => JSON.parse(s) as Record<string, unknown>);
    return type === undefined ? all : all.filter((f) => f.type === type);
  }
}

const SCENE_BUFFER = JSON.stringify({
  type: "excalidraw",
  version: 2,
  source: "test",
  elements: [],
  appState: {},
  files: {},
});

const sockets: FakeSocket[] = [];
let visibility: DocumentVisibilityState = "visible";
const tauriListeners = new Map<string, Set<(e: { payload: unknown }) => void>>();

function installTauriEventStub(): void {
  tauriListeners.clear();
  Object.defineProperty(window, "__TAURI__", {
    configurable: true,
    value: {
      event: {
        listen: async (event: string, handler: (e: { payload: unknown }) => void) => {
          let set = tauriListeners.get(event);
          if (!set) {
            set = new Set();
            tauriListeners.set(event, set);
          }
          set.add(handler);
          return () => {
            set?.delete(handler);
          };
        },
      },
    },
  });
}

function emitTauriEvent(event: string, payload: unknown): void {
  for (const handler of tauriListeners.get(event) ?? []) {
    handler({ payload });
  }
}

// The host counts the replacements backing a page for the page's whole life,
// so every test takes generations no earlier test told.
let nextGeneration = 1;
let nextReplacedSequence = 10_000;

/// A replacement the host counts, as generation `generation` (a new one
/// unless given).
function emitReplaced(generation = nextGeneration++): number {
  emitTauriEvent("mobile-recovery-state", {
    phase: "ready",
    sequence: nextReplacedSequence++,
    replaced: true,
    affectsCurrentPage: true,
    replacementGeneration: generation,
  });
  return generation;
}

/// What a server that takes a board's opt-in names on the first snapshot of
/// `sock`: the path it dialed and the client id it dialed with.
function dialedEcho(sock: FakeSocket): { path: string | null; client: string | undefined } {
  const query = new URL(sock.url).searchParams;
  return { path: query.get("path"), client: query.get("client") ?? undefined };
}

function sceneSnap(sock: FakeSocket, version: number, elements: WireElement[] = [], appState: WireAppState = {}, dirty = false) {
  return {
    type: "snapshot",
    path: new URL(sock.url).searchParams.get("path"),
    version,
    elements,
    appState,
    files: {},
    dirty,
    mtime_ns: String(version),
    size: SCENE_BUFFER.length,
    conflicted: false,
    cursors: [],
  };
}

function setVisibility(state: DocumentVisibilityState): void {
  visibility = state;
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => visibility,
  });
  document.dispatchEvent(new Event("visibilitychange"));
}

function dispatchPersistedPageshow(): void {
  const ev = new Event("pageshow") as Event & { persisted: boolean };
  Object.defineProperty(ev, "persisted", { value: true });
  window.dispatchEvent(ev);
}

function elem(id: string, version = 1): WireElement {
  return { id, type: "rectangle", version, versionNonce: 1, isDeleted: false };
}

function openAttachedBoundScene(path = "board.excalidraw", hello: unknown = { type: "hello" }, inLayout = false) {
  const made = fileTab({
    id: `scene-${path}`,
    path,
    fileKind: "text",
    content: SCENE_BUFFER,
    saved: SCENE_BUFFER,
    savedMtimeNs: "1000000000",
    mode: "canvas",
  });
  // A tab the layout holds is the one a released session's answer stamps.
  if (inLayout) resetLayout([made]);
  const tab = inLayout ? readTab(made.id)! : made;
  const session = acquireSceneSession(tab)!;
  const pending: WireElement[] = [];
  // The appState each snapshot handed the board, in order.
  const handed: (WireAppState | undefined)[] = [];
  const binding: SceneCanvasBinding = {
    applySnapshot: (elements, appState) => {
      handed.push(appState);
      // Remove any pending elements that the authority snapshot already holds
      // at the same or newer version (mirrors ExcalidrawCanvas reconciliation).
      for (const el of elements) {
        const idx = pending.findIndex((p) => p.id === el.id && (p.version ?? 0) <= (el.version ?? 0));
        if (idx >= 0) pending.splice(idx, 1);
      }
    },
    applyUpdate: () => {},
    collaboratorsChanged: () => {},
    hasPendingLocal: () => pending.length > 0,
    forgetBroadcast: (elements) => {
      for (const el of elements) {
        if (!pending.some((p) => p.id === el.id)) pending.push(el);
      }
    },
    flushPendingLocal: () => {
      if (pending.length === 0) return;
      if (session.pushScene([...pending])) pending.length = 0;
    },
    replaceScene: () => {
      pending.length = 0;
    },
  };
  session.bindCanvas(binding);
  const s0 = sockets.at(-1)!;
  s0.open();
  s0.frame(hello);
  s0.frame({
    type: "snapshot",
    path,
    version: 1,
    elements: [],
    appState: {},
    files: {},
    mtime_ns: "1",
    size: SCENE_BUFFER.length,
    conflicted: false,
    cursors: [],
  });
  return { tab, session, s0, pending, binding, handed };
}

beforeEach(() => {
  vi.useFakeTimers();
  sockets.length = 0;
  visibility = "visible";
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => visibility,
  });
  installTauriEventStub();
  setSocketFactory((url) => new FakeSocket(url) as unknown as WebSocket);
  resetLayout();
  resetSceneSyncForTests();
});

afterEach(() => {
  resetSceneSyncForTests();
  setSocketFactory(null);
  delete (window as unknown as { __TAURI__?: unknown }).__TAURI__;
  tauriListeners.clear();
  vi.useRealTimers();
});

describe("sceneSync narrow post-wake reconnection", () => {
  test("generic wake signals never close an OPEN, CONNECTING, or pre-snapshot scene socket", () => {
    const { tab, s0 } = openAttachedBoundScene("open.excalidraw");
    expect(sockets).toHaveLength(1);

    setVisibility("hidden");
    vi.setSystemTime(Date.now() + WAKE_GAP_MS + 4_000);
    setVisibility("visible");
    dispatchPersistedPageshow();
    window.dispatchEvent(new Event("online"));
    vi.advanceTimersByTime(WAKE_PROBE_MS);

    expect(s0.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);
    releaseSceneSession(tab.id);

    // CONNECTING and pre-snapshot sockets stay open too.
    sockets.length = 0;
    const tab2 = fileTab({
      id: "scene-connecting",
      path: "connecting.excalidraw",
      fileKind: "text",
      content: SCENE_BUFFER,
      saved: SCENE_BUFFER,
      mode: "canvas",
    });
    acquireSceneSession(tab2);
    const sConn = sockets[0]!;
    setVisibility("hidden");
    setVisibility("visible");
    expect(sConn.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);
    sConn.open();
    sConn.frame({ type: "hello" });
    window.dispatchEvent(new Event("online"));
    expect(sConn.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);
    releaseSceneSession(tab2.id);
  });

  test("generic wake expedites backoff once across a burst and replays local strokes after the replacement snapshot", () => {
    const { tab, s0, pending, binding } = openAttachedBoundScene("backoff.excalidraw");
    s0.drop();
    pending.push(elem("stroke-1", 2));
    binding.flushPendingLocal();
    expect(sockets).toHaveLength(1);

    setVisibility("hidden");
    vi.setSystemTime(Date.now() + WAKE_GAP_MS + 4_000);
    setVisibility("visible");
    dispatchPersistedPageshow();
    window.dispatchEvent(new Event("online"));
    vi.advanceTimersByTime(WAKE_PROBE_MS);

    expect(sockets).toHaveLength(2);
    const s1 = sockets[1]!;
    expect(s1.closedByClient).toBe(false);
    s1.open();
    s1.frame({ type: "hello" });
    expect(s1.frames("push")).toHaveLength(0);
    s1.frame({
      type: "snapshot",
      path: tab.path,
      version: 1,
      elements: [],
      appState: {},
      files: {},
      mtime_ns: "1",
      size: SCENE_BUFFER.length,
      conflicted: false,
      cursors: [],
    });
    expect(s1.frames("push")).toHaveLength(1);
    releaseSceneSession(tab.id);
  });

  test("mobile-recovery-state ready redials an OPEN scene socket once only when replaced and affectsCurrentPage are true, and a later replacement retires the CONNECTING redial once", () => {
    const { tab, s0 } = openAttachedBoundScene("mobile.excalidraw");

    emitTauriEvent("mobile-recovery-state", { phase: "ready" });
    emitTauriEvent("mobile-recovery-state", { phase: "ready", replaced: true, affectsCurrentPage: false });
    emitTauriEvent("mobile-recovery-state", { phase: "ready", replaced: false, affectsCurrentPage: true });
    expect(s0.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);

    emitTauriEvent("mobile-recovery-state", { phase: "ready", replaced: true, affectsCurrentPage: true });
    expect(s0.closedByClient).toBe(true);
    expect(sockets).toHaveLength(2);

    // A later replacement retires the CONNECTING redial, which rode the
    // transport it replaced; told again, the same one leaves the new redial.
    const s1 = sockets[1]!;
    const g = emitReplaced();
    expect(s1.closedByClient).toBe(true);
    expect(sockets).toHaveLength(3);
    emitReplaced(g);
    expect(sockets[2]!.closedByClient).toBe(false);
    expect(sockets).toHaveLength(3);
    releaseSceneSession(tab.id);
  });

  test("a replaced transport retires a scene socket with an unacknowledged stroke at once; its late ack reaches nothing and the stroke the new snapshot lacks is offered again", () => {
    const { tab, session, s0 } = openAttachedBoundScene("mobile-inflight-ack.excalidraw");
    expect(session.pushScene([elem("stroke-1", 2)])).toBe(true);
    expect(s0.frames("push")).toHaveLength(1);

    emitReplaced();
    expect(s0.closedByClient, "the retired socket is closed at once").toBe(true);
    expect(sockets).toHaveLength(2);
    const s1 = sockets[1]!;

    // The old socket's ack, late, settles nothing.
    s0.frame({ type: "push-ok", version: 2, changed: true });
    expect(tab.unresolvedLivePush).toBe(true);
    expect(session.closeReading().unresolved).toBe(true);

    // The server never took the stroke: the new snapshot lacks it, and it
    // goes again.
    s1.open();
    s1.frame({ type: "hello" });
    s1.frame(sceneSnap(s1, 1));
    const pushes = s1.frames("push");
    expect(pushes).toHaveLength(1);
    expect((pushes[0]!.elements as WireElement[]).map((e) => e.id)).toEqual(["stroke-1"]);
    releaseSceneSession(tab.id);
  });

  test("a replaced transport retires a scene socket with unacknowledged and queued strokes at once and offers again only the strokes the new snapshot lacks", () => {
    const { tab, session, s0, pending } = openAttachedBoundScene("mobile-inflight-close.excalidraw");
    const s1Elem = elem("stroke-1", 2);
    const s2Elem = elem("stroke-2", 3);
    expect(session.pushScene([s1Elem])).toBe(true);
    expect(session.pushScene([s2Elem])).toBe(true);
    expect(s0.frames("push")).toHaveLength(1);

    emitReplaced();
    expect(s0.closedByClient).toBe(true);
    expect(sockets).toHaveLength(2);
    const s1 = sockets[1]!;
    // Nothing goes back to the board before the new socket's snapshot says
    // what the server holds.
    expect(pending).toEqual([]);
    s1.open();
    s1.frame({ type: "hello" });
    // Authority accepted stroke-1 before the retire, did not receive queued stroke-2.
    s1.frame(sceneSnap(s1, 2, [s1Elem]));

    // Only unaccepted stroke-2 is re-offered; accepted stroke-1 is not doubled.
    const pushes = s1.frames("push");
    expect(pushes).toHaveLength(1);
    expect((pushes[0]!.elements as WireElement[]).map((e) => e.id)).toEqual(["stroke-2"]);
    releaseSceneSession(tab.id);
  });

  test("a replaced transport retires an open scene socket carrying unbound unresolved claims, and the claims go to the board that binds after the next snapshot", () => {
    const { tab, session, s0, binding } = openAttachedBoundScene("mobile-unbound-unresolved.excalidraw");
    expect(session.pushScene([elem("stroke-u", 2)])).toBe(true);
    expect(s0.frames("push")).toHaveLength(1);

    // Unbind canvas before drop so releaseUnaccepted parks stroke-u in unboundClaims.
    session.unbindCanvas(binding);
    s0.drop();
    vi.advanceTimersByTime(500);
    expect(sockets).toHaveLength(2);
    const s1 = sockets[1]!;
    s1.open();
    s1.frame({ type: "hello" });
    s1.frame(sceneSnap(s1, 1));

    emitReplaced();
    expect(s1.closedByClient).toBe(true);
    expect(sockets).toHaveLength(3);
    const s2 = sockets[2]!;
    s2.open();
    s2.frame({ type: "hello" });
    s2.frame(sceneSnap(s2, 1));
    const waiting = session.closeReading();
    expect(waiting.unboundClaims).toBe(true);
    expect(waiting.atRisk).toBe(true);
    session.bindCanvas(binding);
    const pushes = s2.frames("push");
    expect(pushes).toHaveLength(1);
    expect((pushes[0]!.elements as WireElement[]).map((e) => e.id)).toEqual(["stroke-u"]);
    releaseSceneSession(tab.id);
  });
});

describe("what a close reads of a drawing session", () => {
  test("a replaced transport hands the board the new snapshot's appState, a peer's key included, under this window's claim, and offers again only the queued stroke with it", () => {
    const { tab, session, s0, handed } = openAttachedBoundScene("queued-peer.excalidraw");
    const s1Elem = elem("stroke-1", 2);
    const s2Elem = elem("stroke-2", 3);
    expect(session.pushScene([s1Elem], { theme: "dark" })).toBe(true);
    expect(session.pushScene([s2Elem])).toBe(true);
    // A peer's appState change reaches the old socket while this window's
    // push is on the wire.
    s0.frame({ type: "update", version: 3, elements: [], appState: { theme: "dark", gridSize: 20 } });

    emitReplaced();
    expect(s0.closedByClient).toBe(true);
    const s1 = sockets.at(-1)!;
    s1.open();
    s1.frame({ type: "hello" });
    // The authority took stroke-1 and this window's theme before the
    // retire, then the peer's grid; the queued stroke never reached it.
    s1.frame(sceneSnap(s1, 3, [s1Elem], { theme: "dark", gridSize: 20 }));

    expect(handed.at(-1)).toEqual({ theme: "dark", gridSize: 20 });
    const pushes = s1.frames("push");
    expect(pushes).toHaveLength(1);
    expect((pushes[0]!.elements as WireElement[]).map((e) => e.id)).toEqual(["stroke-2"]);
    expect(pushes[0]!.appState).toEqual({ theme: "dark", gridSize: 20 });
    releaseSceneSession(tab.id);
  });

  test("a drawing's acknowledged push stays at risk until a clean flush, even on a socket whose hello names durable-ack", async () => {
    const { tab, session, s0 } = openAttachedBoundScene("durable-drawing.excalidraw", { type: "hello", caps: ["durable-ack"] });
    expect(session.pushScene([elem("stroke-1", 2)])).toBe(true);
    let r = session.closeReading();
    expect(r.pushInFlight).toBe(true);
    expect(r.atRisk).toBe(true);

    s0.frame({ type: "push-ok", version: 2, changed: true });
    await vi.advanceTimersByTimeAsync(2_500);
    r = session.closeReading();
    expect(r.pushInFlight).toBe(false);
    expect(r.unresolved).toBe(false);
    expect(r.ownPushUnflushed).toBe(true);
    expect(r.atRisk).toBe(true);

    s0.frame({ type: "flush", dirty: true, mtime_ns: "2", size: 1 });
    expect(session.closeReading().atRisk).toBe(true);
    s0.frame({ type: "flush", dirty: false, mtime_ns: "3", size: 1 });
    expect(session.closeReading().atRisk).toBe(false);
    releaseSceneSession(tab.id);
  });

  test("a peer's change alone and a push that changed nothing leave a drawing with nothing at risk", () => {
    const { tab, session, s0 } = openAttachedBoundScene("peer-only.excalidraw");
    s0.frame({ type: "update", version: 2, elements: [elem("peer-1", 1)] });
    expect(session.closeReading().atRisk).toBe(false);

    expect(session.pushScene([elem("peer-1", 1)])).toBe(true);
    s0.frame({ type: "push-ok", version: 2, changed: false });
    const r = session.closeReading();
    expect(r.ownPushUnflushed).toBe(false);
    expect(r.atRisk).toBe(false);
    releaseSceneSession(tab.id);
  });

  test("a tab's mark of a push in doubt reads unresolved until the session's first snapshot judges it", () => {
    const path = "push-mark.excalidraw";
    const made = fileTab({
      id: `scene-${path}`,
      path,
      fileKind: "text",
      content: SCENE_BUFFER,
      saved: SCENE_BUFFER,
      savedMtimeNs: "1",
      mode: "canvas",
    });
    made.unresolvedLivePush = true;
    resetLayout([made]);
    const session = acquireSceneSession(readTab(made.id)!)!;
    const r = session.closeReading();
    expect(r.unresolved).toBe(true);
    expect(r.atRisk).toBe(true);
    const s0 = sockets.at(-1)!;
    s0.open();
    s0.frame({ type: "hello" });
    s0.frame({ ...sceneSnap(s0, 1), ...dialedEcho(s0) });
    expect(session.closeReading().unresolved).toBe(false);
    releaseSceneSession(made.id);
  });

  test("a wait reads a first snapshot only once the board has offered what it holds: the push it sends keeps the wait going until the scene is written", async () => {
    const path = "first-offer.excalidraw";
    const made = fileTab({
      id: `scene-${path}`,
      path,
      fileKind: "text",
      content: SCENE_BUFFER,
      saved: SCENE_BUFFER,
      savedMtimeNs: "1",
      mode: "canvas",
    });
    made.unresolvedLivePush = true;
    resetLayout([made]);
    const session = acquireSceneSession(readTab(made.id)!)!;
    const pending: WireElement[] = [elem("drawn-offline", 2)];
    session.bindCanvas({
      applySnapshot: () => {},
      applyUpdate: () => {},
      collaboratorsChanged: () => {},
      hasPendingLocal: () => pending.length > 0,
      forgetBroadcast: () => {},
      flushPendingLocal: () => {
        if (pending.length > 0 && session.pushScene([...pending])) pending.length = 0;
      },
      replaceScene: () => {},
    });
    const s0 = sockets.at(-1)!;
    s0.open();
    s0.frame({ type: "hello" });
    let outcome: string | null = null;
    void session.whenSettled(Date.now() + 2_000).then((o) => { outcome = o; });

    s0.frame({ ...sceneSnap(s0, 1), ...dialedEcho(s0) });
    await Promise.resolve();
    expect(s0.frames("push")).toHaveLength(1);
    expect(outcome).toBeNull();
    s0.frame({ type: "push-ok", version: 2, changed: true });
    s0.frame({ type: "flush", dirty: false, mtime_ns: "2", size: SCENE_BUFFER.length });
    await Promise.resolve();
    expect(outcome).toBe("settled");
    releaseSceneSession(made.id);
  });

  test("a change the attached board holds and has not offered keeps a drawing at risk", () => {
    const { tab, session, pending } = openAttachedBoundScene("pending-board.excalidraw");
    expect(session.closeReading().atRisk).toBe(false);
    pending.push(elem("stroke-p", 2));
    const r = session.closeReading();
    expect(r.pendingCanvas).toBe(true);
    expect(r.atRisk).toBe(true);
    releaseSceneSession(tab.id);
  });

  test("the unsaved mark a tab brings keeps its drawing at risk until a clean flush, and a wait on it ends there", async () => {
    const path = "marked-board.excalidraw";
    const made = fileTab({
      id: `scene-${path}`,
      path,
      fileKind: "text",
      content: SCENE_BUFFER,
      saved: SCENE_BUFFER,
      savedMtimeNs: "1",
      mode: "canvas",
    });
    made.unresolvedLiveSave = true;
    resetLayout([made]);
    const tab = readTab(made.id)!;
    const session = acquireSceneSession(tab)!;
    const s0 = sockets.at(-1)!;
    s0.open();
    s0.frame({ type: "hello" });
    s0.frame(sceneSnap(s0, 1, [], {}, true));
    const r = session.closeReading();
    expect(r.unsavedMark).toBe(true);
    expect(r.unresolved).toBe(false);
    expect(r.ownPushUnflushed).toBe(false);
    expect(r.atRisk).toBe(true);

    let outcome: string | null = null;
    void session.whenSettled(Date.now() + 2_000).then((o) => { outcome = o; });
    s0.frame({ type: "flush", dirty: false, mtime_ns: "2", size: SCENE_BUFFER.length });
    await Promise.resolve();
    expect(readTab(tab.id)!.unresolvedLiveSave).toBe(false);
    expect(outcome).toBe("settled");
    releaseSceneSession(tab.id);
  });

  test("a wait ends when the board's mirror ends the tab's unsaved mark, with no frame behind it", async () => {
    const path = "mirror-ends-mark.excalidraw";
    const made = fileTab({
      id: `scene-${path}`,
      path,
      fileKind: "text",
      content: SCENE_BUFFER,
      saved: `${SCENE_BUFFER} `,
      savedMtimeNs: "1",
      mode: "canvas",
    });
    made.unresolvedLiveSave = true;
    resetLayout([made]);
    const session = acquireSceneSession(readTab(made.id)!)!;
    session.bindCanvas({
      applySnapshot: () => {},
      applyUpdate: () => {},
      collaboratorsChanged: () => {},
      hasPendingLocal: () => false,
      forgetBroadcast: () => {},
      flushPendingLocal: () => {},
      replaceScene: () => {},
    });
    const s0 = sockets.at(-1)!;
    s0.open();
    s0.frame({ type: "hello" });
    s0.frame({ ...sceneSnap(s0, 1), ...dialedEcho(s0) });
    // The buffer is not the saved text yet: the snapshot leaves the mark.
    expect(readTab(made.id)!.unresolvedLiveSave).toBe(true);
    let outcome: string | null = null;
    void session.whenSettled(Date.now() + 2_000).then((o) => { outcome = o; });
    await Promise.resolve();
    expect(outcome).toBeNull();

    session.bufferMirrored();
    await Promise.resolve();
    expect(readTab(made.id)!.unresolvedLiveSave).toBe(false);
    expect(outcome).toBe("settled");
    releaseSceneSession(made.id);
  });

  test("a push an ended session of the tab left unwritten keeps the next session's drawing at risk until the scene is written", () => {
    const { tab, session, s0 } = openAttachedBoundScene("handed-on.excalidraw", { type: "hello" }, true);
    expect(session.pushScene([elem("stroke-1", 2)])).toBe(true);
    s0.frame({ type: "push-ok", version: 2, changed: true });
    releaseSceneSession(tab.id, { immediate: true });

    const next = acquireSceneSession(readTab(tab.id)!)!;
    let r = next.closeReading();
    expect(r.ownPushUnflushed).toBe(false);
    expect(r.unflushedHandoff).toBe(true);
    expect(r.atRisk).toBe(true);
    const s1 = sockets.at(-1)!;
    s1.open();
    s1.frame({ type: "hello" });
    s1.frame(sceneSnap(s1, 2, [elem("stroke-1", 2)]));
    r = next.closeReading();
    expect(r.unflushedHandoff).toBe(false);
    releaseSceneSession(tab.id);
  });

  test("a queued push and an appState claim each keep a drawing at risk", () => {
    const { tab, session } = openAttachedBoundScene("queued-claim.excalidraw");
    expect(session.pushScene([elem("stroke-1", 2)])).toBe(true);
    expect(session.pushScene([elem("stroke-2", 2)], { theme: "dark" })).toBe(true);
    const r = session.closeReading();
    expect(r.queued).toBe(true);
    expect(r.appStateClaim).toBe(true);
    expect(r.atRisk).toBe(true);
    releaseSceneSession(tab.id);
  });

  test("with nothing at risk a drawing's wait is answered now and sets no timer", async () => {
    const { tab, session } = openAttachedBoundScene("scene-nothing.excalidraw");
    expect(session.settledNow()).toBe("settled");
    const timers = vi.getTimerCount();
    const wait = session.whenSettled(Date.now() + 2_000);
    expect(vi.getTimerCount()).toBe(timers);
    await expect(wait).resolves.toBe("settled");
    releaseSceneSession(tab.id);
  });

  test("a wait on a drawing across a replacement keeps waiting on the redial and ends settled once the stroke it offers again is written", async () => {
    const { tab, session } = openAttachedBoundScene("scene-wait-replaced.excalidraw");
    expect(session.pushScene([elem("stroke-1", 2)])).toBe(true);
    let outcome: string | null = null;
    void session.whenSettled(Date.now() + 2_000).then((o) => { outcome = o; });

    emitReplaced();
    await Promise.resolve();
    expect(outcome).toBeNull();
    const s1 = sockets.at(-1)!;
    s1.open();
    s1.frame({ type: "hello" });
    s1.frame(sceneSnap(s1, 1));
    expect(s1.frames("push")).toHaveLength(1);
    await Promise.resolve();
    expect(outcome).toBeNull();
    s1.frame({ type: "push-ok", version: 2, changed: true });
    s1.frame({ type: "flush", dirty: false, mtime_ns: "2", size: SCENE_BUFFER.length });
    await Promise.resolve();
    expect(outcome).toBe("settled");
    releaseSceneSession(tab.id);
  });

  test("a wait on a drawing ends at its deadline or its signal with its timer and its signal's listener gone, and answers at once where either has passed", async () => {
    const { tab, session } = openAttachedBoundScene("scene-wait-ends.excalidraw");
    expect(session.pushScene([elem("stroke-1", 2)])).toBe(true);
    expect(session.settledNow()).toBeNull();
    const timers = vi.getTimerCount();
    const abort = new AbortController();
    const add = vi.spyOn(abort.signal, "addEventListener");
    const remove = vi.spyOn(abort.signal, "removeEventListener");
    const byDeadline = session.whenSettled(Date.now() + 1_000, abort.signal);
    expect(vi.getTimerCount()).toBe(timers + 1);
    await vi.advanceTimersByTimeAsync(1_000);
    await expect(byDeadline).resolves.toBe("deadline");
    expect(remove).toHaveBeenCalledWith("abort", add.mock.calls[0]![1]);
    expect(vi.getTimerCount()).toBe(timers);

    const bySignal = session.whenSettled(Date.now() + 1_000, abort.signal);
    abort.abort();
    await expect(bySignal).resolves.toBe("aborted");
    expect(vi.getTimerCount()).toBe(timers);
    await expect(session.whenSettled(Date.now() + 1_000, abort.signal)).resolves.toBe("aborted");
    await expect(session.whenSettled(Date.now() - 1)).resolves.toBe("deadline");
    expect(vi.getTimerCount()).toBe(timers);
    releaseSceneSession(tab.id);
  });

  test("a wait on a drawing whose signal already aborted or whose deadline already passed answers before any timer runs, and arms none", async () => {
    const { tab, session } = openAttachedBoundScene("scene-wait-passed.excalidraw");
    expect(session.pushScene([elem("stroke-1", 2)])).toBe(true);
    expect(session.settledNow()).toBeNull();
    const abort = new AbortController();
    abort.abort();
    const timers = vi.getTimerCount();
    const answers: string[] = [];
    void session.whenSettled(Date.now() + 1_000, abort.signal).then((v) => answers.push(v));
    void session.whenSettled(Date.now() - 1).then((v) => answers.push(v));
    const armed = vi.getTimerCount() - timers;
    await Promise.resolve();
    await Promise.resolve();

    expect({ answers, armed }).toEqual({ answers: ["aborted", "deadline"], armed: 0 });
    releaseSceneSession(tab.id);
  });

  test("a wait on a drawing ends settled at the clean flush after its ack, and a lost socket answers down", async () => {
    const { tab, session, s0 } = openAttachedBoundScene("scene-wait.excalidraw");
    expect(session.pushScene([elem("stroke-1", 2)])).toBe(true);
    const timers = vi.getTimerCount();
    let outcome: string | null = null;
    void session.whenSettled(Date.now() + 2_000).then((o) => { outcome = o; });
    expect(vi.getTimerCount()).toBe(timers + 1);
    s0.frame({ type: "push-ok", version: 2, changed: true });
    await Promise.resolve();
    expect(outcome).toBeNull();
    s0.frame({ type: "flush", dirty: false, mtime_ns: "2", size: 1 });
    await Promise.resolve();
    expect(outcome).toBe("settled");
    expect(vi.getTimerCount()).toBe(timers);

    expect(session.pushScene([elem("stroke-2", 2)])).toBe(true);
    const down = session.whenSettled(Date.now() + 2_000);
    s0.drop();
    await expect(down).resolves.toBe("down");
    releaseSceneSession(tab.id);
  });

  test("a wait on a drawing whose socket is lost answers down at once, before any timer runs", async () => {
    const { tab, session, s0 } = openAttachedBoundScene("scene-wait-lost.excalidraw");
    expect(session.pushScene([elem("stroke-1", 2)])).toBe(true);
    let outcome: string | null = null;
    void session.whenSettled(Date.now() + 2_000).then((o) => (outcome = o));
    s0.drop();
    for (let i = 0; i < 5; i++) await Promise.resolve();

    expect({ outcome, now: session.settledNow() }).toEqual({ outcome: "down", now: "down" });
    releaseSceneSession(tab.id);
  });

  test("a pending wait on a drawing ends when its signal aborts, before any timer runs", async () => {
    const { tab, session } = openAttachedBoundScene("scene-wait-abort.excalidraw");
    expect(session.pushScene([elem("stroke-1", 2)])).toBe(true);
    const abort = new AbortController();
    let outcome: string | null = null;
    void session.whenSettled(Date.now() + 1_000, abort.signal).then((o) => (outcome = o));
    abort.abort();
    for (let i = 0; i < 5; i++) await Promise.resolve();

    expect(outcome).toBe("aborted");
    releaseSceneSession(tab.id);
  });

  test("a drawing released with its push on the wire is read and waited on until its answer and the flush that writes it", async () => {
    const { tab, session, s0 } = openAttachedBoundScene("released-wait.excalidraw", { type: "hello" }, true);
    expect(session.pushScene([elem("stroke-1", 2)])).toBe(true);
    releaseSceneSession(tab.id, { immediate: true, untilAnswered: true });
    const released = sceneSessionForClose(tab.id);
    expect(released).toBe(session);
    expect(released!.closeReading().releasedAnswerWait).toBe(true);
    let outcome: string | null = null;
    void released!.whenSettled(Date.now() + 2_000).then((o) => { outcome = o; });

    s0.frame({ type: "push-ok", version: 2, changed: true });
    await Promise.resolve();
    expect(outcome).toBeNull();
    s0.frame({ type: "flush", dirty: false, mtime_ns: "2", size: 1 });
    await Promise.resolve();
    expect(outcome).toBe("settled");
    expect(sceneSessionForClose(tab.id)).toBeUndefined();
  });

  test("a drawing released with its push on the wire stops waiting on its socket when the transport is replaced, and leaves the push in doubt", async () => {
    const { tab, session, s0 } = openAttachedBoundScene("released-replaced.excalidraw", { type: "hello" }, true);
    expect(session.pushScene([elem("stroke-1", 2)])).toBe(true);
    releaseSceneSession(tab.id, { immediate: true, untilAnswered: true });
    const versionAtRelease = readTab(tab.id)!.authorityVersion;
    const wait = session.whenSettled(Date.now() + 2_000);

    emitReplaced();
    // No answer can come: the wait ends, and not as settled.
    await expect(wait).resolves.toBe("down");
    expect(s0.closedByClient, "the socket kept for the answer rode the replaced transport").toBe(true);
    expect(sockets).toHaveLength(1);
    const live = readTab(tab.id)!;
    expect(live.unresolvedLivePush).toBe(true);
    expect(live.unresolvedLiveSave).toBe(true);
    expect(sceneSessionForClose(tab.id)).toBeUndefined();

    // Its answer, late, stamps nothing.
    s0.frame({ type: "push-ok", version: 2, changed: true });
    expect(readTab(tab.id)!.authorityVersion).toBe(versionAtRelease);
    expect(readTab(tab.id)!.unresolvedLivePush).toBe(true);
  });

  test("a released drawing's wait on its socket ends at a replacement before any timer runs", async () => {
    const { tab, session, s0 } = openAttachedBoundScene("released-replaced-now.excalidraw", { type: "hello" }, true);
    expect(session.pushScene([elem("stroke-1", 2)])).toBe(true);
    releaseSceneSession(tab.id, { immediate: true, untilAnswered: true });
    let outcome: string | null = null;
    void session.whenSettled(Date.now() + 2_000).then((v) => (outcome = v));
    emitReplaced();
    for (let i = 0; i < 5; i++) await Promise.resolve();

    expect({ outcome, closed: s0.closedByClient }).toEqual({ outcome: "down", closed: true });
  });
});
