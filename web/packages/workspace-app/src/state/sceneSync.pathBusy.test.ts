// @vitest-environment jsdom
//
// A scene socket's attach that meets a path another operation holds: the server sends its hello, then `{"type":"error","reason":"path-busy","message":"path busy"}`, then closes with 1008. The refusal is transient: the session does not stop, it asks the files route nothing about the file, it dials again once its backoff has passed, and that dial's snapshot attaches it, on a first attach and on one after the session degraded alike. On fake time, with every HTTP request recorded.

import { afterEach, beforeEach, describe, expect, test, vi, type MockInstance } from "vitest";
import { recordRequests, stopRecordingRequests, type RecordedRequest } from "../__tests__/fetch";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { setSocketFactory, WS_RECONNECT_BACKOFF_MAX_MS, WS_RECONNECT_BACKOFF_MIN_MS } from "../api/transport";
import {
  acquireSceneSession,
  resetSceneSyncForTests,
  type SceneCanvasBinding,
  type SceneSession,
  type WireElement,
} from "./sceneSync.svelte";
import type { FileTab } from "./tabs.svelte";

const PATH = "boards/b.excalidraw";
const SCENE_BUFFER = JSON.stringify({ type: "excalidraw", version: 2, source: "test", elements: [], appState: {}, files: {} });

/// A scene socket as the transport's factory hands one out: the test opens it, delivers the server's frames and closes it with the server's code.
class SceneSocket {
  readyState = 0;
  closedByClient = false;
  onopen: (() => void) | null = null;
  onmessage: ((e: { data: string }) => void) | null = null;
  onclose: ((e: { code: number }) => void) | null = null;
  onerror: (() => void) | null = null;
  constructor(readonly url: string) {
    sockets.push(this);
  }
  send(): void {}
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
  closeFromServer(code: number): void {
    this.readyState = 3;
    this.onclose?.({ code });
  }
}

const sockets: SceneSocket[] = [];
const lastSocket = (): SceneSocket => sockets[sockets.length - 1]!;

/// A canvas that records the snapshots the session hands it.
class Canvas implements SceneCanvasBinding {
  snapshots: unknown[][] = [];
  applySnapshot(elements: WireElement[]): void {
    this.snapshots.push(elements.map((el) => el.id));
  }
  applyUpdate(): void {}
  collaboratorsChanged(): void {}
  hasPendingLocal(): boolean {
    return false;
  }
  flushPendingLocal(): void {}
  forgetBroadcast(): void {}
  replaceScene(): void {}
}

const BUSY = { type: "error", reason: "path-busy", message: "path busy" };

function snapshot(ids: string[] = []): unknown {
  const elements = ids.map((id) => ({ id, type: "rectangle", version: 1, versionNonce: 1, index: "a1", isDeleted: false }));
  return { type: "snapshot", path: PATH, version: 0, elements, appState: {}, files: {}, dirty: false, conflicted: false, mtime_ns: "1751234567890123456", cursors: [] };
}

let requests: RecordedRequest[] = [];
let warn: MockInstance<typeof console.warn>;

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.setItem("chan.scenesync", "1");
  sockets.length = 0;
  setSocketFactory((url) => new SceneSocket(url) as unknown as WebSocket);
  requests = recordRequests();
  warn = vi.spyOn(console, "warn").mockImplementation(() => {});
});

afterEach(() => {
  resetSceneSyncForTests();
  setSocketFactory(null);
  stopRecordingRequests();
  resetLayout([]);
  vi.restoreAllMocks();
  vi.useRealTimers();
  localStorage.clear();
});

/// A board tab in the layout, its session acquired with a canvas bound.
function boardSession(): { tab: FileTab; session: SceneSession; canvas: Canvas } {
  resetLayout([fileTab({ id: "board", fileKind: "text", path: PATH, content: SCENE_BUFFER, saved: SCENE_BUFFER, savedMtimeNs: "1000000000", mode: "canvas" })]);
  const tab = readTab("board")!;
  const session = acquireSceneSession(tab)!;
  const canvas = new Canvas();
  session.bindCanvas(canvas);
  return { tab, session, canvas };
}

/// The socket opens and hears the hello, then the path-busy error and the close that follows it; the turns after them run, where a check of the file would start.
async function refusedBusy(sock: SceneSocket): Promise<void> {
  sock.open();
  sock.frame({ type: "hello" });
  sock.frame(BUSY);
  sock.closeFromServer(1008);
  for (let i = 0; i < 10; i += 1) await Promise.resolve();
}

/// Every request that asked the files route about a file.
function fileReads(): string[] {
  return requests.filter((r) => r.method === "GET" && r.path.startsWith("/api/fs")).map((r) => r.path);
}

/// How many path-busy errors the session heard on its live socket: each is logged as it is handled.
function busyHeard(): number {
  return warn.mock.calls.filter((call) => call[0] === "[chan] scene session error" && call[2] === "path-busy").length;
}

/// Moves time on, ten milliseconds at a time, until the session dials again, and answers how long that took.
async function nextDial(): Promise<number> {
  const dials = sockets.length;
  let waited = 0;
  while (sockets.length === dials && waited < 30_000) {
    await vi.advanceTimersByTimeAsync(10);
    waited += 10;
  }
  return waited;
}

describe("a scene attach refused because the path is busy", () => {
  test("on the first attach: the session stays connecting, asks nothing of the file, dials again after its backoff and attaches at that dial's snapshot", async () => {
    const { tab, session, canvas } = boardSession();
    await refusedBusy(lastSocket());
    const refused = { state: tab.doc?.state, dials: sockets.length };
    await vi.advanceTimersByTimeAsync(WS_RECONNECT_BACKOFF_MIN_MS - 1);
    const beforeBackoff = sockets.length;
    await vi.advanceTimersByTimeAsync(1);
    const retry = lastSocket();
    retry.open();
    retry.frame({ type: "hello" });
    retry.frame(snapshot(["a"]));

    expect({ heard: busyHeard(), refused, beforeBackoff, dials: sockets.length, state: tab.doc?.state, reaches: session.reachesAuthority(), adopted: canvas.snapshots, fileReads: fileReads(), missing: tab.fileMissing })
      .toEqual({ heard: 1, refused: { state: "connecting", dials: 1 }, beforeBackoff: 1, dials: 2, state: "attached", reaches: true, adopted: [["a"]], fileReads: [], missing: null });
  });

  test("again and again: each refusal is followed by a dial in backoff, never at once, and nothing asks about the file", async () => {
    const { tab } = boardSession();
    const waits: number[] = [];
    for (let refusal = 0; refusal < 5; refusal += 1) {
      await refusedBusy(lastSocket());
      waits.push(await nextDial());
    }

    expect({
      heard: busyHeard(),
      timed: waits.every((w) => w >= WS_RECONNECT_BACKOFF_MIN_MS && w <= WS_RECONNECT_BACKOFF_MAX_MS),
      dials: sockets.length,
      state: tab.doc?.state,
      fileReads: fileReads(),
      missing: tab.fileMissing,
    }).toEqual({ heard: 5, timed: true, dials: 6, state: "connecting", fileReads: [], missing: null });
  });

  test("after an outage degraded the session: the refusal leaves it degraded, it dials again after its backoff, asks nothing of the file, and attaches", async () => {
    const { tab, session, canvas } = boardSession();
    const first = lastSocket();
    first.open();
    first.frame({ type: "hello" });
    first.frame(snapshot());
    // The server goes away: each dial closes before a frame, until the grace has passed.
    first.closeFromServer(1006);
    while (tab.doc?.state !== "degraded" && sockets.length < 20) {
      await nextDial();
      lastSocket().closeFromServer(1006);
    }
    const degraded = tab.doc?.state;
    await nextDial();
    const dials = sockets.length;
    await refusedBusy(lastSocket());
    const refused = tab.doc?.state;
    const waited = await nextDial();
    const retry = lastSocket();
    retry.open();
    retry.frame({ type: "hello" });
    retry.frame(snapshot(["a"]));

    expect({ heard: busyHeard(), degraded, refused, timed: waited >= WS_RECONNECT_BACKOFF_MIN_MS && waited <= WS_RECONNECT_BACKOFF_MAX_MS, redialed: sockets.length === dials + 1, state: tab.doc?.state, reaches: session.reachesAuthority(), adopted: canvas.snapshots.at(-1), fileReads: fileReads(), missing: tab.fileMissing })
      .toEqual({ heard: 1, degraded: "degraded", refused: "degraded", timed: true, redialed: true, state: "attached", reaches: true, adopted: ["a"], fileReads: [], missing: null });
  });
});
