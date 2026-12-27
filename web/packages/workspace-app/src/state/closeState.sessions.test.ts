// @vitest-environment jsdom
//
// What a close reads of a drawing its live session holds: the drawing's terms from its session, released or live. Every tab at risk needs a recovery copy. What a close reads of a live-synced document is its pump's (`docSyncReplica.close.test.ts`).
//
// Sessions run over fake sockets, as the session module's own tests drive them, with fake timers; the recovery copies are installed as the app installs them, so a tab's lifetime has started and its copy status speaks.

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import "../api/desktop";
import { setSocketFactory } from "../api/transport";
import type { WorkspaceInfo } from "../api/types";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { installRecovery, recoveryKeys } from "../__tests__/recoveryStorage";
import { atRisk, riskReasons } from "./closeState.svelte";
import { needsCopy } from "./recoveryCopies.svelte";
import {
  acquireSceneSession,
  releaseSceneSession,
  resetSceneSyncForTests,
  type SceneCanvasBinding,
  type WireElement,
} from "./sceneSync.svelte";
import type { FileTab } from "./tabs.svelte";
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
}

const sockets: FakeSocket[] = [];
const forgets: Array<() => void> = [];

beforeEach(() => {
  vi.useFakeTimers();
  sockets.length = 0;
  setSocketFactory((url) => new FakeSocket(url) as unknown as WebSocket);
  resetLayout();
  resetSceneSyncForTests();
  workspace.info = { root: "/ws" } as unknown as WorkspaceInfo;
  forgets.push(installRecovery());
});

afterEach(() => {
  resetSceneSyncForTests();
  for (const forget of forgets.splice(0).reverse()) forget();
  resetLayout([]);
  flushSync();
  workspace.info = null;
  for (const key of recoveryKeys()) localStorage.removeItem(key);
  setSocketFactory(null);
  vi.useRealTimers();
});

/// What the close reads of `tab`, with whether the registry keeps its copy.
function reading(tab: FileTab) {
  return { atRisk: atRisk(tab), reasons: riskReasons(tab), needsCopy: needsCopy(tab) };
}

/// The `hello` of a server that records a push before it answers it.
const DURABLE_HELLO = { type: "hello", caps: ["durable-ack"] };
const PLAIN_HELLO = { type: "hello" };

// ---------------------------------------------------------------------------
// Drawings.

const SCENE_BUFFER = JSON.stringify({ type: "excalidraw", version: 2, source: "test", elements: [], appState: {}, files: {} });

function sceneSnap(sock: FakeSocket, version: number, elements: WireElement[] = []) {
  return {
    type: "snapshot",
    path: new URL(sock.url).searchParams.get("path"),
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
  s0.frame(sceneSnap(s0, 1));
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
    s1.frame(sceneSnap(s1, 1));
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
