// @vitest-environment jsdom
//
// What a close reads of a tab a live session holds: a document's terms from
// its session, the one proof that narrows its disk-only evidence (the exact
// echo of the batch, after a `hello` naming durable-ack, on the current
// socket), and a drawing's terms from its session, released or live. Every
// tab at risk needs a recovery copy.
//
// Sessions run over fake sockets, as the session modules' own tests drive
// them, with fake timers; the recovery copies are installed as the app
// installs them, so a tab's lifetime has started and its copy status speaks.

import { EditorState } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import "../api/desktop";
import { setSocketFactory } from "../api/transport";
import type { WorkspaceInfo } from "../api/types";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { installRecovery, recoveryKeys } from "../__tests__/recoveryStorage";
import { atRisk, readClose, riskReasons } from "./closeState.svelte";
import { acquireDocSession, resetDocSyncForTests, type DocSession } from "./docSync.svelte";
import { needsCopy } from "./recoveryCopies.svelte";
import {
  acquireSceneSession,
  releaseSceneSession,
  resetSceneSyncForTests,
  type SceneCanvasBinding,
  type WireElement,
} from "./sceneSync.svelte";
import { registerPendingEditFlush, type FileTab } from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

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

const sockets: FakeSocket[] = [];
const tauriListeners = new Map<string, Set<(e: { payload: unknown }) => void>>();
const forgets: Array<() => void> = [];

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

// The host counts the replacements backing a page for the page's whole life,
// so every test takes generations no earlier test told.
let nextGeneration = 1;
let nextReplacedSequence = 10_000;

/// A transport replacement the host counts, for this page.
function emitReplaced(): void {
  for (const handler of tauriListeners.get("mobile-recovery-state") ?? []) {
    handler({
      payload: {
        phase: "ready",
        sequence: nextReplacedSequence++,
        replaced: true,
        affectsCurrentPage: true,
        replacementGeneration: nextGeneration++,
      },
    });
  }
}

async function flushMicro(): Promise<void> {
  for (let i = 0; i < 8; i++) await Promise.resolve();
}

beforeEach(() => {
  vi.useFakeTimers();
  sockets.length = 0;
  localStorage.setItem("chan.docsync", "1");
  installTauriEventStub();
  setSocketFactory((url) => new FakeSocket(url) as unknown as WebSocket);
  resetLayout();
  resetDocSyncForTests();
  resetSceneSyncForTests();
  workspace.info = { root: "/ws" } as unknown as WorkspaceInfo;
  forgets.push(installRecovery());
});

afterEach(() => {
  resetDocSyncForTests();
  resetSceneSyncForTests();
  for (const forget of forgets.splice(0).reverse()) forget();
  resetLayout([]);
  flushSync();
  workspace.info = null;
  for (const key of recoveryKeys()) localStorage.removeItem(key);
  setSocketFactory(null);
  delete (window as unknown as { __TAURI__?: unknown }).__TAURI__;
  tauriListeners.clear();
  vi.useRealTimers();
});

/// What the close reads of `tab`, with whether the registry keeps its copy.
function reading(tab: FileTab) {
  return { atRisk: atRisk(tab), reasons: riskReasons(tab), needsCopy: needsCopy(tab) };
}

// ---------------------------------------------------------------------------
// Documents.

/// The `hello` of a server that records a push before it answers it.
const DURABLE_HELLO = { type: "hello", caps: ["durable-ack"] };
const PLAIN_HELLO = { type: "hello" };

function snap(doc: string, version = 0, path = "notes/a.md") {
  return {
    type: "snapshot",
    path,
    version,
    doc,
    dirty: false,
    mtime_ns: "1000000000",
    size: doc.length,
    conflicted: false,
    cursors: [],
  };
}

function mountEditor(tab: FileTab, session: DocSession): { view: EditorView; cleanup: () => void } {
  const target = document.createElement("div");
  document.body.append(target);
  const view = new EditorView({
    state: EditorState.create({
      doc: tab.content,
      extensions: [
        session.extension(),
        EditorView.updateListener.of((u) => {
          if (u.docChanged) tab.content = u.state.doc.toString();
        }),
      ],
    }),
    parent: target,
  });
  return {
    view,
    cleanup() {
      view.destroy();
      target.remove();
    },
  };
}

function typeAtEnd(view: EditorView, text: string): void {
  const pos = view.state.doc.length;
  view.dispatch({ changes: { from: pos, insert: text }, selection: { anchor: pos + text.length } });
}

type Updates = { clientID: string; changes: unknown }[];

/// The updates of the `n`th push `sock` carried.
function pushed(sock: FakeSocket, n = 0): Updates {
  return sock.frames("push")[n]!.updates as Updates;
}

/// A document tab the layout holds, its session attached over a socket
/// whose `hello` is `hello`, with an editor bound.
async function openDoc(path: string, hello: unknown = DURABLE_HELLO, doc = "hello", partial: Partial<FileTab> = {}) {
  resetLayout([fileTab({ id: `tab-${path}`, path, content: doc, saved: doc, savedMtimeNs: "1000000000", mode: "source", ...partial })]);
  flushSync();
  const tab = readTab(`tab-${path}`)!;
  const session = acquireDocSession(tab)!;
  const editor = mountEditor(tab, session);
  forgets.push(editor.cleanup);
  await flushMicro();
  const s0 = sockets.at(-1)!;
  s0.open();
  s0.frame(hello);
  s0.frame(snap(doc, 0, path));
  await flushMicro();
  return { tab, session, s0, view: editor.view };
}

/// `openDoc` with one edit typed and its exact echo taken on the socket.
async function echoedDoc(path: string, hello: unknown = DURABLE_HELLO) {
  const opened = await openDoc(path, hello);
  typeAtEnd(opened.view, "A");
  await flushMicro();
  opened.s0.frame({ type: "updates", version: 0, updates: pushed(opened.s0) });
  await flushMicro();
  return opened;
}

describe("what puts a document a live session holds at risk", () => {
  test("an edit the server has not echoed, its push in doubt", async () => {
    const { tab, view } = await openDoc("unechoed.md");
    typeAtEnd(view, "A");
    await flushMicro();
    expect(reading(tab)).toEqual({ atRisk: true, reasons: ["unsaved-text", "unresolved-push", "doc-unechoed"], needsCopy: true });
  });

  test("a push echoed on a socket that named no capability, until its answer and then until the file holds it", async () => {
    const { tab, s0 } = await echoedDoc("plain.md", PLAIN_HELLO);
    const echoed = reading(tab);
    s0.frame({ type: "push-ok", version: 1 });
    await flushMicro();
    const answered = reading(tab);
    s0.frame({ type: "flush", dirty: false, mtime_ns: "2000000000", size: 6 });
    await flushMicro();
    expect({ echoed, answered, written: reading(tab) }).toEqual({
      echoed: { atRisk: true, reasons: ["unresolved-push", "doc-disk-only"], needsCopy: true },
      answered: { atRisk: true, reasons: ["doc-disk-only"], needsCopy: true },
      written: { atRisk: false, reasons: [], needsCopy: false },
    });
  });

  test("a write the server failed, which also raises the tab's unsaved mark", async () => {
    const { tab, s0 } = await echoedDoc("failed-write.md");
    s0.frame({ type: "flush", dirty: true, error: "disk full" });
    await flushMicro();
    expect(reading(tab)).toEqual({
      atRisk: true,
      reasons: ["unsaved-mark", "doc-write-error", "doc-disk-only"],
      needsCopy: true,
    });
  });

  test("a conflict the server holds with the disk, with nothing of this window's unsent", async () => {
    const { tab, s0 } = await openDoc("conflict.md");
    s0.frame({ type: "conflict", active: true });
    await flushMicro();
    expect(reading(tab)).toEqual({ atRisk: true, reasons: ["doc-conflict"], needsCopy: true });
  });

  test("a stale answer naming an update the session has not heard, though the batch's echo came on a durable socket", async () => {
    const { tab, s0 } = await echoedDoc("stale.md");
    s0.frame({ type: "push-stale", version: 2 });
    await flushMicro();
    expect(reading(tab)).toEqual({ atRisk: true, reasons: ["doc-stale-latch"], needsCopy: true });
  });

  test("a first-attach question the session asks, until the person takes the disk's text at a resolution", async () => {
    const path = "choice.md";
    resetLayout([fileTab({ id: `tab-${path}`, path, content: "hello", saved: "hello", mode: "source" })]);
    flushSync();
    const tab = readTab(`tab-${path}`)!;
    // The editor's first commit at the snapshot throws, so the tab cannot say
    // its input was taken in, and the session asks.
    let commits = 0;
    const commit = (): void => {
      if (commits++ === 0) throw new Error("editor commit failed");
    };
    forgets.push(registerPendingEditFlush(tab.id, { send: commit, hold: () => { commit(); return false; } }));
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const session = acquireDocSession(tab)!;
    forgets.push(mountEditor(tab, session).cleanup);
    await flushMicro();
    const s0 = sockets.at(-1)!;
    s0.open();
    s0.frame(PLAIN_HELLO);
    s0.frame(snap("hello", 0, path));
    await flushMicro();
    const asked = reading(tab);
    session.resetForDiskText();
    expect({ asked, tookDisk: { atRisk: atRisk(tab), reasons: riskReasons(tab) } }).toEqual({
      asked: { atRisk: true, reasons: ["first-attach"], needsCopy: true },
      tookDisk: { atRisk: false, reasons: [] },
    });
  });

  test("a batch given up for the server's text that can still land", async () => {
    const path = "fence.md";
    resetLayout([
      fileTab({
        id: `tab-${path}`,
        path,
        content: "helloA",
        saved: "hello",
        savedMtimeNs: "1000000000",
        authorityVersion: 0,
        unresolvedLivePush: true,
        lastLivePushText: "helloA",
        mode: "source",
      }),
    ]);
    flushSync();
    const tab = readTab(`tab-${path}`)!;
    acquireDocSession(tab);
    await flushMicro();
    const s0 = sockets.at(-1)!;
    s0.open();
    s0.frame(PLAIN_HELLO);
    s0.frame(snap("hello", 0, path));
    await flushMicro();
    expect(reading(tab)).toEqual({
      atRisk: true,
      reasons: ["unsaved-text", "save", "first-attach", "unresolved-push", "doc-unechoed", "doc-discard-fence"],
      needsCopy: true,
    });
  });
});

describe("the one proof that narrows a document's disk-only evidence", () => {
  test("an exact echo after a durable hello on the current socket leaves nothing at risk while its answer is held past 2 s", async () => {
    const { tab } = await echoedDoc("narrowed.md");
    await vi.advanceTimersByTimeAsync(2_500);
    const r = readClose({ kind: "page" });
    expect({ tab: reading(tab), unconfirmedCount: r.unconfirmedCount, atRisk: r.atRisk }).toEqual({
      tab: { atRisk: false, reasons: [], needsCopy: true },
      unconfirmedCount: 0,
      atRisk: [],
    });
  });

  test("the tab's text other than its saved text stays at risk beside it", async () => {
    const { tab } = await echoedDoc("narrowed-text.md");
    tab.content = "helloA, and more";
    expect(reading(tab)).toEqual({ atRisk: true, reasons: ["unsaved-text"], needsCopy: true });
  });

  test("a newer edit stays at risk", async () => {
    const { tab, view } = await echoedDoc("narrowed-newer.md");
    typeAtEnd(view, "B");
    await flushMicro();
    expect(reading(tab)).toEqual({ atRisk: true, reasons: ["unsaved-text", "doc-unechoed"], needsCopy: true });
  });

  test("an echo that came before its socket's hello is no proof", async () => {
    const { tab, view } = await openDoc("before-hello.md");
    emitReplaced();
    const s1 = sockets.at(-1)!;
    s1.open();
    s1.frame(snap("hello", 0, "before-hello.md"));
    await flushMicro();
    typeAtEnd(view, "A");
    await flushMicro();
    s1.frame({ type: "updates", version: 0, updates: pushed(s1) });
    s1.frame(DURABLE_HELLO);
    await flushMicro();
    expect(reading(tab)).toEqual({ atRisk: true, reasons: ["unresolved-push", "doc-disk-only"], needsCopy: true });
  });

  test("a replaced socket drops the proof, and the unsaved mark its unanswered push left stands", async () => {
    const { tab } = await echoedDoc("replaced.md");
    const proved = reading(tab);
    emitReplaced();
    expect({ proved, replaced: reading(tab) }).toEqual({
      proved: { atRisk: false, reasons: [], needsCopy: true },
      replaced: { atRisk: true, reasons: ["unsaved-mark", "doc-disk-only"], needsCopy: true },
    });
  });

  test("the tab's unsaved mark is never narrowed, though the push's exact echo came after a durable hello on the current socket", async () => {
    const path = "marked.md";
    const made = fileTab({ id: `tab-${path}`, path, content: "hello", saved: "hello", mode: "source" });
    made.unresolvedLiveSave = true;
    made.saveError = "Save unconfirmed: the server has not said the file holds this text";
    resetLayout([made]);
    flushSync();
    const tab = readTab(made.id)!;
    const session = acquireDocSession(tab)!;
    const editor = mountEditor(tab, session);
    forgets.push(editor.cleanup);
    await flushMicro();
    const s0 = sockets.at(-1)!;
    s0.open();
    s0.frame(DURABLE_HELLO);
    s0.frame({ ...snap("hello", 0, path), dirty: true });
    await flushMicro();
    typeAtEnd(editor.view, "A");
    await flushMicro();
    const sent = pushed(s0);
    emitReplaced();
    const s1 = sockets.at(-1)!;
    s1.open();
    s1.frame(DURABLE_HELLO);
    s1.frame({ type: "updates", version: 0, updates: sent });
    s1.frame({ type: "conflict", active: false });
    s1.frame({ type: "flush", dirty: true });
    await flushMicro();
    const r = session.closeReading();
    expect({ socket: r.echoProof?.socket === (s1 as unknown), durable: r.durable, afterHello: r.echoProof?.afterHello }).toEqual({
      socket: true,
      durable: true,
      afterHello: true,
    });
    expect(reading(tab)).toEqual({ atRisk: true, reasons: ["unsaved-mark", "doc-disk-only"], needsCopy: true });
  });
});

// ---------------------------------------------------------------------------
// Drawings.

const SCENE_BUFFER = JSON.stringify({ type: "excalidraw", version: 2, source: "test", elements: [], appState: {}, files: {} });

function sceneSnap(version: number, elements: WireElement[] = []) {
  return {
    type: "snapshot",
    version,
    elements,
    appState: {},
    files: {},
    dirty: false,
    mtime_ns: String(version),
    size: SCENE_BUFFER.length,
    conflicted: false,
    cursors: [],
  };
}

function elem(id: string, version = 1): WireElement {
  return { id, type: "rectangle", version, versionNonce: 1, isDeleted: false };
}

/// A drawing tab the layout holds, its session attached with a board bound
/// whose unoffered strokes are `pending`.
function openScene(path: string) {
  resetLayout([
    fileTab({
      id: `scene-${path}`,
      path,
      fileKind: "text",
      content: SCENE_BUFFER,
      saved: SCENE_BUFFER,
      savedMtimeNs: "1000000000",
      mode: "canvas",
    }),
  ]);
  flushSync();
  const tab = readTab(`scene-${path}`)!;
  const session = acquireSceneSession(tab)!;
  const pending: WireElement[] = [];
  const binding: SceneCanvasBinding = {
    applySnapshot: (elements) => {
      for (const el of elements) {
        const idx = pending.findIndex((p) => p.id === el.id && (p.version ?? 0) <= (el.version ?? 0));
        if (idx >= 0) pending.splice(idx, 1);
      }
    },
    applyUpdate: () => {},
    collaboratorsChanged: () => {},
    hasPendingLocal: () => pending.length > 0,
    forgetBroadcast: (elements) => {
      for (const el of elements) if (!pending.some((p) => p.id === el.id)) pending.push(el);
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
  s0.frame(PLAIN_HELLO);
  s0.frame(sceneSnap(1));
  return { tab, session, s0, pending, binding };
}

describe("what puts a drawing at risk", () => {
  test("a push on the wire, its outcome in doubt", () => {
    const { tab, session } = openScene("in-flight.excalidraw");
    expect(session.pushScene([elem("stroke-1", 2)])).toBe(true);
    expect(reading(tab)).toEqual({ atRisk: true, reasons: ["unresolved-push", "scene-push-in-flight"], needsCopy: true });
  });

  test("a push queued behind it and an appState key this window picked", () => {
    const { tab, session } = openScene("queued.excalidraw");
    expect(session.pushScene([elem("stroke-1", 2)])).toBe(true);
    expect(session.pushScene([elem("stroke-2", 2)], { theme: "dark" })).toBe(true);
    expect(reading(tab)).toEqual({
      atRisk: true,
      reasons: ["unresolved-push", "scene-push-in-flight", "scene-queued", "scene-app-state-claim"],
      needsCopy: true,
    });
  });

  test("an acknowledged push that changed the scene, until a clean flush, even on a socket whose hello names durable-ack", () => {
    const { tab, session, s0 } = openScene("acked.excalidraw");
    s0.frame(DURABLE_HELLO);
    expect(session.pushScene([elem("stroke-1", 2)])).toBe(true);
    s0.frame({ type: "push-ok", version: 2, changed: true });
    const acked = reading(tab);
    s0.frame({ type: "flush", dirty: false, mtime_ns: "3", size: 1 });
    expect({ acked, written: reading(tab) }).toEqual({
      acked: { atRisk: true, reasons: ["scene-own-push-unflushed"], needsCopy: true },
      written: { atRisk: false, reasons: [], needsCopy: false },
    });
  });

  test("a change the attached board holds and has not offered", () => {
    const { tab, pending } = openScene("pending.excalidraw");
    pending.push(elem("stroke-p", 2));
    expect(reading(tab)).toEqual({ atRisk: true, reasons: ["scene-pending-canvas"], needsCopy: true });
  });

  test("strokes handed back with no board bound to offer them", () => {
    const { tab, session, s0, binding } = openScene("unbound.excalidraw");
    expect(session.pushScene([elem("stroke-u", 2)])).toBe(true);
    session.unbindCanvas(binding);
    s0.drop();
    vi.advanceTimersByTime(500);
    const s1 = sockets.at(-1)!;
    s1.open();
    s1.frame(PLAIN_HELLO);
    s1.frame(sceneSnap(1));
    expect(reading(tab)).toEqual({ atRisk: true, reasons: ["unsaved-mark", "unresolved-push", "scene-unbound-claims"], needsCopy: true });
  });

  test("a session released with its push on the wire, while it waits for the answer, and the tab's own mark of that push, which the released session no longer reads", () => {
    const { tab, session } = openScene("released.excalidraw");
    expect(session.pushScene([elem("stroke-1", 2)])).toBe(true);
    releaseSceneSession(tab.id, { immediate: true, untilAnswered: true });
    expect({ sessionReads: session.closeReading().unresolved, tabMark: readTab(tab.id)!.unresolvedLivePush }).toEqual({
      sessionReads: false,
      tabMark: true,
    });
    expect(reading(tab)).toEqual({ atRisk: true, reasons: ["unresolved-push", "scene-released-answer-wait"], needsCopy: true });
  });

  test("a push an ended session left unwritten, read by the next session and with no session", () => {
    const { tab, session, s0 } = openScene("handed-on.excalidraw");
    expect(session.pushScene([elem("stroke-1", 2)])).toBe(true);
    s0.frame({ type: "push-ok", version: 2, changed: true });
    releaseSceneSession(tab.id, { immediate: true });
    const ended = reading(tab);
    acquireSceneSession(readTab(tab.id)!);
    expect({ ended, next: reading(tab) }).toEqual({
      ended: { atRisk: true, reasons: ["unflushed"], needsCopy: true },
      next: { atRisk: true, reasons: ["scene-unflushed-handoff"], needsCopy: true },
    });
  });
});
