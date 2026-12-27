// Fakes for the scene session tests: the scene socket the transport's factory hands out, which a test opens, feeds the server's frames and closes with the server's code, and a canvas binding that records what the session hands it and offers what the test leaves pending, as ExcalidrawCanvas.svelte does.

import { setSocketFactory } from "../api/transport";
import type { SceneCanvasBinding, SceneSession, WireAppState, WireElement, WireFiles } from "../state/sceneSync.svelte";
import { fileTab } from "./tabs";
import type { FileTab } from "../state/tabs.svelte";

export const SCENE_PATH = "boards/b.excalidraw";

/// The file time a snapshot names by default.
export const SCENE_MTIME = "1751234567890123456";

export const SCENE_BUFFER = JSON.stringify({ type: "excalidraw", version: 2, source: "test", elements: [], appState: {}, files: {} });

export class FakeSceneSocket {
  url: string;
  readyState = 0; // CONNECTING
  sent: string[] = [];
  closedByClient = false;
  onopen: (() => void) | null = null;
  onmessage: ((e: { data: string }) => void) | null = null;
  onclose: ((e: { code: number }) => void) | null = null;
  onerror: (() => void) | null = null;
  constructor(url: string) {
    this.url = url;
    sceneSockets.push(this);
  }
  send(s: string): void {
    this.sent.push(s);
  }
  close(): void {
    this.closedByClient = true;
    this.readyState = 3;
  }
  // -- server-side test controls --
  open(): void {
    this.readyState = 1;
    this.onopen?.();
  }
  frame(f: unknown): void {
    this.onmessage?.({ data: JSON.stringify(f) });
  }
  /// The first frame of every accepted upgrade.
  hello(): void {
    this.frame({ type: "hello" });
  }
  closeFromServer(code: number): void {
    this.readyState = 3;
    this.onclose?.({ code });
  }
  /// The query this socket dialed.
  query(): URLSearchParams {
    return new URL(this.url, "http://page.test").searchParams;
  }
  frames(type?: string): Record<string, unknown>[] {
    const all = this.sent.map((s) => JSON.parse(s) as Record<string, unknown>);
    return type === undefined ? all : all.filter((f) => f.type === type);
  }
}

/// Every scene socket dialed since `installSceneSockets`, in order.
export const sceneSockets: FakeSceneSocket[] = [];

export const lastSceneSocket = (): FakeSceneSocket => sceneSockets[sceneSockets.length - 1]!;

export function installSceneSockets(): void {
  sceneSockets.length = 0;
  setSocketFactory((url) => new FakeSceneSocket(url) as unknown as WebSocket);
}

export function removeSceneSockets(): void {
  setSocketFactory(null);
}

let nextBoardTab = 0;

/// A drawing tab on its board, its text the file's.
export function boardTab(partial: Partial<FileTab> = {}): FileTab {
  nextBoardTab += 1;
  return fileTab({
    fileKind: "text",
    id: `board-tab-${nextBoardTab}`,
    path: SCENE_PATH,
    content: SCENE_BUFFER,
    saved: SCENE_BUFFER,
    savedMtimeNs: "1000000000",
    mode: "canvas",
    ...partial,
  });
}

export function sceneElement(id: string, version = 1, extra: Record<string, unknown> = {}): WireElement {
  return { id, type: "rectangle", version, versionNonce: 1, index: "a1", isDeleted: false, ...extra };
}

export type SnapshotExtra = Partial<{
  path: string;
  version: number;
  client: string | null;
  dirty: boolean;
  conflicted: boolean;
  mtime_ns: string | null;
  cursors: unknown[];
  appState: WireAppState;
  files: WireFiles;
}>;

/// A snapshot as chan-server sends it, at `SCENE_PATH` unless `extra` names another path.
export function sceneSnapshot(elements: WireElement[] = [], extra: SnapshotExtra = {}): Record<string, unknown> {
  return {
    type: "snapshot",
    path: SCENE_PATH,
    version: 0,
    elements,
    appState: {},
    files: {},
    dirty: false,
    conflicted: false,
    mtime_ns: SCENE_MTIME,
    cursors: [],
    ...extra,
  };
}

/// A snapshot that echoes the client id `sock` dialed and names the path it dialed, as a server that takes a board's opt-in answers every such socket first.
export function echoedSnapshot(sock: FakeSceneSocket, elements: WireElement[] = [], extra: SnapshotExtra = {}): Record<string, unknown> {
  return sceneSnapshot(elements, { path: sock.query().get("path") ?? SCENE_PATH, client: sock.query().get("client"), ...extra });
}

export class FakeCanvas implements SceneCanvasBinding {
  snapshots: { elements: WireElement[]; appState: WireAppState | undefined; files: WireFiles }[] = [];
  updates: { elements: WireElement[]; appState?: WireAppState; files?: WireFiles }[] = [];
  /// The board's unmarked changes: elements, files, and the appState keys it changed.
  pending: WireElement[] = [];
  pendingFiles: WireFiles = {};
  pendingAppState: WireAppState | null = null;
  constructor(readonly session: SceneSession) {}
  applySnapshot(elements: WireElement[], appState: WireAppState | undefined, files: WireFiles): void {
    this.snapshots.push({ elements, appState, files });
    this.adopt(elements, appState, files);
  }
  applyUpdate(f: { elements: WireElement[]; appState?: WireAppState; files?: WireFiles }): void {
    this.updates.push(f);
    this.adopt(f.elements, f.appState, f.files);
  }
  /// An element a frame holds at the same or a newer version is the authority's, a file it names is known, and a handed appState replaces the board's unless the session keeps an offered key as a claim.
  private adopt(elements: WireElement[], appState?: WireAppState, files?: WireFiles): void {
    const held = new Map(elements.map((el) => [el.id, Number(el.version)]));
    this.pending = this.pending.filter((el) => !(Number(el.version) <= (held.get(el.id) ?? -1)));
    if (files !== undefined) {
      this.pendingFiles = Object.fromEntries(Object.entries(this.pendingFiles).filter(([k]) => !(k in files)));
    }
    if (appState !== undefined && !this.session.keepsAppStateClaim()) this.pendingAppState = null;
  }
  collaboratorsChanged(): void {}
  hasPendingLocal(): boolean {
    return this.pending.length > 0;
  }
  /// Offer what is pending: the elements and files stay pending unless the session took them; an appState is marked at the offer.
  flushPendingLocal(): void {
    const files = Object.keys(this.pendingFiles).length > 0 ? this.pendingFiles : undefined;
    const appState = this.pendingAppState ?? undefined;
    if (this.pending.length === 0 && files === undefined && appState === undefined) return;
    const taken = this.session.pushScene(this.pending, appState, files);
    this.pendingAppState = null;
    if (taken) {
      this.pending = [];
      this.pendingFiles = {};
    }
  }
  forgetBroadcast(elements: WireElement[], files?: WireFiles): void {
    this.pending.push(...elements);
    if (files !== undefined) this.pendingFiles = { ...this.pendingFiles, ...files };
  }
  replaceScene(): void {
    this.pending = [];
    this.pendingFiles = {};
    this.pendingAppState = null;
  }
}

/// A canvas bound to `session`.
export function bindFakeCanvas(session: SceneSession): FakeCanvas {
  const canvas = new FakeCanvas(session);
  session.bindCanvas(canvas);
  return canvas;
}
