// @vitest-environment jsdom

// Bound-editor tests for DocSession narrow post-wake reconnection, mobile
// transport replacement, and what a close reads of a session and waits on.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { EditorState } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import "../api/desktop";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import {
  acquireDocSession,
  releaseDocSession,
  resetDocSyncForTests,
  type DocSession,
} from "./docSync.svelte";
import { fileTab as harnessFileTab, readTab, resetLayout } from "../__tests__/tabs";
import { endUnsavedMark, isDirty, registerPendingEditFlush, saveTab, type FileTab } from "./tabs.svelte";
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

async function flushMicro(): Promise<void> {
  for (let i = 0; i < 8; i++) await Promise.resolve();
}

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

function mountEditor(tab: FileTab, session: DocSession) {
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
  view.dispatch({
    changes: { from: pos, insert: text },
    selection: { anchor: pos + text.length },
  });
}

/// The `hello` of a server that records a push before it answers it.
const DURABLE_HELLO = { type: "hello", caps: ["durable-ack"] };

async function openAttachedBoundDoc(path = "notes/a.md", doc = "hello", hello: unknown = { type: "hello" }) {
  const tab = harnessFileTab({
    id: `tab-${path}`,
    path,
    content: doc,
    saved: doc,
    savedMtimeNs: "1000000000",
    mode: "source",
  });
  const session = acquireDocSession(tab)!;
  const mounted = mountEditor(tab, session);
  await flushMicro();
  const s0 = sockets.at(-1)!;
  s0.open();
  s0.frame(hello);
  s0.frame(snap(doc, 0, path));
  await flushMicro();
  return { tab, session, s0, view: mounted.view, cleanup: mounted.cleanup };
}

type Updates = { clientID: string; changes: unknown }[];

/// The updates of the `n`th push `sock` carried.
function pushed(sock: FakeSocket, n = 0): Updates {
  return sock.frames("push")[n]!.updates as Updates;
}

beforeEach(() => {
  vi.useFakeTimers();
  sockets.length = 0;
  localStorage.setItem("chan.docsync", "1");
  visibility = "visible";
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => visibility,
  });
  installTauriEventStub();
  setSocketFactory((url) => new FakeSocket(url) as unknown as WebSocket);
  resetLayout();
  resetDocSyncForTests();
});

afterEach(() => {
  resetDocSyncForTests();
  setSocketFactory(null);
  delete (window as unknown as { __TAURI__?: unknown }).__TAURI__;
  tauriListeners.clear();
  vi.useRealTimers();
});

describe("docSync narrow post-wake reconnection", () => {
  test("generic wake signals never close an OPEN, CONNECTING, or pre-snapshot doc socket", async () => {
    const { tab, s0, view, cleanup } = await openAttachedBoundDoc("narrow-open.md");
    // Even with an in-flight push, generic wake must leave the OPEN socket alone.
    typeAtEnd(view, "A");
    await flushMicro();
    expect(s0.frames("push")).toHaveLength(1);

    setVisibility("hidden");
    vi.setSystemTime(Date.now() + WAKE_GAP_MS + 5_000);
    setVisibility("visible");
    dispatchPersistedPageshow();
    window.dispatchEvent(new Event("online"));
    vi.advanceTimersByTime(WAKE_PROBE_MS);

    expect(s0.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);
    cleanup();
    releaseDocSession(tab.id);

    // Also check a CONNECTING socket and a socket waiting for its first snapshot.
    sockets.length = 0;
    const tab2 = harnessFileTab({
      id: "tab-connecting",
      path: "narrow-connecting.md",
      content: "hi",
      saved: "hi",
      mode: "source",
    });
    const session2 = acquireDocSession(tab2)!;
    const mounted2 = mountEditor(tab2, session2);
    await flushMicro();
    const connectingSock = sockets[0]!;
    setVisibility("hidden");
    setVisibility("visible");
    window.dispatchEvent(new Event("online"));
    expect(connectingSock.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);

    // Open + hello, still awaiting initial snapshot.
    connectingSock.open();
    connectingSock.frame({ type: "hello" });
    vi.setSystemTime(Date.now() + WAKE_GAP_MS + 5_000);
    vi.advanceTimersByTime(WAKE_PROBE_MS);
    expect(connectingSock.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);
    mounted2.cleanup();
    releaseDocSession(tab2.id);
  });

  test("generic wake expedites reconnect backoff once across a burst of wake signals", async () => {
    const { tab, s0, cleanup } = await openAttachedBoundDoc("narrow-backoff.md");
    s0.drop();
    expect(sockets).toHaveLength(1);

    // Burst of all four wake signals while in backoff must open ONE replacement
    // and must not cancel that CONNECTING replacement.
    setVisibility("hidden");
    vi.setSystemTime(Date.now() + WAKE_GAP_MS + 5_000);
    setVisibility("visible");
    dispatchPersistedPageshow();
    window.dispatchEvent(new Event("online"));
    vi.advanceTimersByTime(WAKE_PROBE_MS);

    expect(sockets).toHaveLength(2);
    expect(sockets[1]!.closedByClient).toBe(false);
    cleanup();
    releaseDocSession(tab.id);
  });

  test("mobile-recovery-state ready redials an OPEN doc socket once only when replaced and affectsCurrentPage are both true, ignoring lower sequences, and a later replacement retires the CONNECTING redial", async () => {
    const { tab, s0, cleanup } = await openAttachedBoundDoc("narrow-mobile.md");

    // Ready without replaced / affectsCurrentPage -> leave OPEN socket alone.
    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 1 });
    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 2, replaced: true, affectsCurrentPage: false });
    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 3, replaced: false, affectsCurrentPage: true });
    expect(s0.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);

    // Lower or equal sequence after sequence 3 must be ignored even with replaced+affectsCurrentPage.
    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 2, replaced: true, affectsCurrentPage: true });
    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 3, replaced: true, affectsCurrentPage: true });
    expect(s0.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);

    // listeners-ready with replaced: true never redials documents; only ready does.
    emitTauriEvent("mobile-recovery-state", { phase: "listeners-ready", sequence: 4, replaced: true, affectsCurrentPage: true });
    expect(s0.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);

    // Ready with replaced: true && affectsCurrentPage: true and higher sequence -> versioned redial of OPEN idle socket once.
    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 5, replaced: true, affectsCurrentPage: true });
    expect(s0.closedByClient).toBe(true);
    expect(sockets).toHaveLength(2);
    expect(sockets[1]!.url, "idle replaced redial must stay incremental (versioned)").toContain("version=0");

    // A later replacement while the redial is CONNECTING retires that socket
    // too: it rode the transport now replaced.
    const s1 = sockets[1]!;
    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 6, replaced: true, affectsCurrentPage: true });
    expect(s1.closedByClient).toBe(true);
    expect(sockets).toHaveLength(3);

    // The same replacement told again leaves the new redial alone.
    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 6, replaced: true, affectsCurrentPage: true });
    expect(sockets[2]!.closedByClient).toBe(false);
    expect(sockets).toHaveLength(3);

    cleanup();
    releaseDocSession(tab.id);
  });

  test("a replaced transport retires a doc socket with a push in flight at once; its late answer reaches nothing and the batch the server never took is sent again under its own client id", async () => {
    const tab = harnessFileTab({
      id: "tab-inflight-ack",
      path: "mobile-inflight-ack.md",
      content: "hello",
      saved: "hello",
      savedMtimeNs: "1000000000",
      mode: "source",
    });
    resetLayout([tab]);
    const live = readTab(tab.id)!;
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
    const session = acquireDocSession(live)!;
    const mounted = mountEditor(live, session);
    await flushMicro();
    const s0 = sockets.at(-1)!;
    s0.open();
    s0.frame({ type: "hello" });
    s0.frame(snap("hello", 0, "mobile-inflight-ack.md"));
    await flushMicro();

    typeAtEnd(mounted.view, "A");
    await flushMicro();
    expect(s0.frames("push")).toHaveLength(1);
    const sent = s0.frames("push")[0]!.updates as { clientID: string; changes: unknown }[];

    emitReplaced();
    expect(s0.closedByClient, "the retired socket is closed at once").toBe(true);
    expect(sockets).toHaveLength(2);
    const s1 = sockets[1]!;
    expect(live.unresolvedLivePush).toBe(true);

    // The old socket's echo and ack, late, change nothing.
    s0.frame({ type: "updates", version: 0, updates: sent });
    s0.frame({ type: "push-ok", version: sent.length });
    await flushMicro();
    expect(live.unresolvedLivePush).toBe(true);
    expect(live.saved).toBe("hello");

    // The new socket's snapshot is at the batch's base: the server never
    // took it, and it goes again as it was sent.
    s1.open();
    s1.frame({ type: "hello" });
    s1.frame(snap("hello", 0, "mobile-inflight-ack.md"));
    await flushMicro();
    expect(s1.frames("push")).toHaveLength(1);
    expect(s1.frames("push")[0]!.updates).toEqual(sent);

    const saving = saveTab(live);
    s1.frame({ type: "updates", version: 0, updates: sent });
    s1.frame({ type: "push-ok", version: sent.length });
    s1.frame({ type: "flush", dirty: false, mtime_ns: "2000000000", size: 6 });
    await flushMicro();
    await saving;

    expect(write).not.toHaveBeenCalled();
    expect(sockets).toHaveLength(2);
    expect(mounted.view.state.doc.toString()).toBe("helloA");
    expect(live.saved).toBe("helloA");
    expect(isDirty(live)).toBe(false);
    expect(live.doc?.state).toBe("attached");
    mounted.cleanup();
    releaseDocSession(live.id);
  });

  test("a new replacement while the redial is CONNECTING retires it again; a duplicate does not, and edits typed meanwhile go after the batch's resend", async () => {
    const { tab, s0, view, cleanup } = await openAttachedBoundDoc("mobile-inflight-close.md");

    typeAtEnd(view, "A");
    await flushMicro();
    expect(s0.frames("push")).toHaveLength(1);
    const originalPush = s0.frames("push")[0]!.updates as { clientID: string; changes: unknown }[];

    const first = emitReplaced();
    expect(s0.closedByClient).toBe(true);
    expect(sockets).toHaveLength(2);
    const s1 = sockets[1]!;

    // The same generation told again, as a replay of it would be, leaves the
    // CONNECTING redial alone; a newer one retires it.
    emitReplaced(first);
    expect(s1.closedByClient).toBe(false);
    expect(sockets).toHaveLength(2);
    emitReplaced();
    expect(s1.closedByClient).toBe(true);
    expect(sockets).toHaveLength(3);
    const s2 = sockets[2]!;

    s2.open();
    s2.frame({ type: "hello" });
    typeAtEnd(view, "B");
    await flushMicro();
    expect(s2.frames("push")).toHaveLength(0);

    // Unchanged-base snapshot keeps the unanswered batch prefix "A" first under
    // its original clientID, then pushes "B" once "A" settles.
    s2.frame(snap("hello", 0, "mobile-inflight-close.md"));
    await flushMicro();
    expect(s2.frames("push")).toHaveLength(1);
    const firstRetry = s2.frames("push")[0]!.updates as { clientID: string; changes: unknown }[];
    expect(firstRetry).toEqual(originalPush);
    expect(tab.unresolvedLivePush).toBe(true);
    expect(tab.unresolvedLiveSave).toBe(true);
    s2.frame({ type: "updates", version: 0, updates: firstRetry });
    s2.frame({ type: "push-ok", version: firstRetry.length });
    await flushMicro();

    expect(s2.frames("push")).toHaveLength(2);
    const secondPush = s2.frames("push")[1]!.updates as { clientID: string; changes: unknown }[];
    s2.frame({ type: "updates", version: firstRetry.length, updates: secondPush });
    s2.frame({ type: "push-ok", version: firstRetry.length + secondPush.length });
    await flushMicro();

    expect(view.state.doc.toString()).toBe("helloAB");
    expect(tab.saved).toBe("helloAB");
    cleanup();
    releaseDocSession(tab.id);
  });

  test("wake with an unanswered batch dials for a fresh snapshot, keeps the batch for judgment, never applies accepted text twice, and preserves timeout sentences", async () => {
    // Case 1: server accepted "A" at v1; wake expedites a fresh snapshot dial,
    // holds "B" typed pre-snapshot, and pushes it at v1 as the whole line it
    // changed, which replaces the line the server holds: "A" is in the
    // document once.
    const { tab: t1, s0: a0, view: v1, cleanup: c1 } = await openAttachedBoundDoc("wake-batch-accepted.md");
    typeAtEnd(v1, "A");
    await flushMicro();
    expect(a0.frames("push")).toHaveLength(1);
    a0.drop();
    expect(t1.unresolvedLivePush).toBe(true);
    expect(t1.saveError).toBe("Save unconfirmed: reconnecting. Your text is still in this tab.");

    setVisibility("hidden");
    vi.setSystemTime(Date.now() + WAKE_GAP_MS + 5_000);
    setVisibility("visible");
    vi.advanceTimersByTime(WAKE_PROBE_MS);
    expect(sockets).toHaveLength(2);
    const a1 = sockets[1]!;
    expect(a1.url, "wake with unanswered batch dials for a fresh snapshot").not.toContain("version=");

    a1.open();
    a1.frame({ type: "hello" });
    typeAtEnd(v1, "B");
    await flushMicro();
    expect(a1.frames("push"), "edit typed pre-snapshot held by push guard").toHaveLength(0);

    a1.frame(snap("helloA", 1, "wake-batch-accepted.md"));
    await flushMicro();
    expect(a1.frames("push")).toHaveLength(1);
    expect(a1.frames("push")[0]!.version).toBe(1);
    const line = a1.frames("push")[0]!.updates as { clientID: string; changes: unknown }[];
    expect(line.map((u) => u.changes)).toEqual([[[6, "helloAB"]]]);
    a1.frame({ type: "updates", version: 1, updates: line });
    a1.frame({ type: "push-ok", version: 2 });
    a1.frame({ type: "flush", dirty: false, mtime_ns: "2000000000", size: 7 });
    await flushMicro();
    expect(v1.state.doc.toString()).toBe("helloAB");
    expect(t1.saved).toBe("helloAB");
    expect(t1.saveError).toBeNull();
    c1();
    releaseDocSession(t1.id);

    // Case 2: unchanged base on wake keeps batch in doubt (clean-clear does NOT
    // clear unresolvedLiveSave) and preserves timeout sentence across wake redial.
    sockets.length = 0;
    const { tab: t2, s0: b0, view: v2, cleanup: c2 } = await openAttachedBoundDoc("wake-batch-doubt.md");
    typeAtEnd(v2, "A");
    await flushMicro();
    const sentUpdates = b0.frames("push")[0]!.updates as { clientID: string; changes: unknown }[];
    b0.drop();

    await vi.advanceTimersByTimeAsync(500);
    const b1 = sockets[1]!;
    b1.open();
    b1.frame({ type: "hello" });
    // Let the 30 s snapshot/answer timeout fire while batch is in doubt.
    await vi.advanceTimersByTimeAsync(30_050);
    expect(t2.doc?.answerTimedOut).toBe(true);
    const timeoutLine = t2.saveError;
    expect(timeoutLine).toContain("Save unconfirmed:");

    // Wake during post-timeout backoff dials fresh without clearing answerTimedOut or saveError.
    setVisibility("hidden");
    vi.setSystemTime(Date.now() + WAKE_GAP_MS + 5_000);
    setVisibility("visible");
    vi.advanceTimersByTime(WAKE_PROBE_MS);
    const b2 = sockets.at(-1)!;
    expect(b2).not.toBe(b1);
    expect(b2.url).not.toContain("version=");
    expect(t2.doc?.answerTimedOut).toBe(true);
    expect(t2.saveError).toBe(timeoutLine);

    // Clean snapshot at unchanged v0 must NOT clear the batch in doubt and keeps the original clientID.
    b2.open();
    b2.frame({ type: "hello" });
    b2.frame(snap("hello", 0, "wake-batch-doubt.md"));
    await flushMicro();
    expect(t2.unresolvedLivePush).toBe(true);
    expect(t2.unresolvedLiveSave).toBe(true);
    expect(b2.frames("push")).toHaveLength(1);
    expect(b2.frames("push")[0]!.updates).toEqual(sentUpdates);
    c2();
    releaseDocSession(t2.id);
  });

  test("a replaced transport retires a doc socket whose push a snapshot on it settled, and nothing that socket says afterwards reaches the session", async () => {
    const { tab, session, s0, view, cleanup } = await openAttachedBoundDoc("mobile-unresolved.md");

    typeAtEnd(view, "A");
    await flushMicro();
    expect(s0.frames("push")).toHaveLength(1);
    // A mid-session snapshot on the same socket past the push's base settles
    // the push's outcome, and leaves it in flight until its stale answer.
    s0.frame(snap("Phello", 7, "mobile-unresolved.md"));
    await flushMicro();

    emitReplaced();
    expect(s0.closedByClient).toBe(true);
    expect(sockets).toHaveLength(2);
    const s1 = sockets[1]!;

    // The stale answer the old socket owed comes late, and another writer's
    // update after it: neither moves what the session heard.
    s0.frame({ type: "push-stale", version: 7 });
    s0.frame({ type: "updates", version: 7, updates: [{ clientID: "peer", changes: [[0, "Z"], 6] }] });
    await flushMicro();
    expect(session.heardAt()?.version).toBe(7);
    expect(sockets).toHaveLength(2);
    expect(s1.closedByClient).toBe(false);
    cleanup();
    releaseDocSession(tab.id);
  });
});

describe("a document session across a replaced transport", () => {
  test("a push the server took before the replacement is settled by the resume's catch-up as its own echo and not sent again, and the unsaved mark the replacement left keeps it at risk on a durable socket until the server says the file holds it", async () => {
    const { tab, session, s0, view, cleanup } = await openAttachedBoundDoc("applied-before.md", "hello", DURABLE_HELLO);
    typeAtEnd(view, "A");
    await flushMicro();
    const sent = pushed(s0);

    emitReplaced();
    expect(s0.closedByClient).toBe(true);
    const s1 = sockets.at(-1)!;
    expect(s1.url, "the redial resumes from the version it holds").toContain("version=0");
    expect(tab.unresolvedLiveSave).toBe(true);

    // The server took the batch before the transport went: the catch-up
    // carries its own updates.
    s1.open();
    s1.frame(DURABLE_HELLO);
    s1.frame({ type: "updates", version: 0, updates: sent });
    s1.frame({ type: "conflict", active: false });
    s1.frame({ type: "flush", dirty: true });
    await flushMicro();

    expect(s1.frames("push")).toHaveLength(0);
    expect(view.state.doc.toString()).toBe("helloA");
    expect(tab.unresolvedLivePush).toBe(false);
    const r = session.closeReading();
    expect(r.unechoed).toBe(false);
    expect(r.unresolved).toBe(false);
    expect(r.durable).toBe(true);
    expect(r.echoProof?.socket).toBe(s1);
    expect(r.diskOnly).toBe(true);
    expect(r.diskOnlyNarrowable).toBe(false);
    expect(r.atRisk).toBe(true);

    s1.frame({ type: "flush", dirty: false, mtime_ns: "2000000000", size: 6 });
    await flushMicro();
    expect(tab.unresolvedLiveSave).toBe(false);
    expect(session.closeReading().atRisk).toBe(false);
    cleanup();
    releaseDocSession(tab.id);
  });

  test("a push the server never took before the replacement is sent again under its own client id once the resume shows it missing, and its echo there settles its doubt while the unsaved mark waits for the file", async () => {
    const { tab, session, s0, view, cleanup } = await openAttachedBoundDoc("never-applied.md", "hello", DURABLE_HELLO);
    typeAtEnd(view, "A");
    await flushMicro();
    const sent = pushed(s0);

    emitReplaced();
    expect(s0.closedByClient).toBe(true);
    const s1 = sockets.at(-1)!;
    s1.open();
    s1.frame(DURABLE_HELLO);
    s1.frame({ type: "conflict", active: false });
    s1.frame({ type: "flush", dirty: false, mtime_ns: "1000000000", size: 5 });
    await flushMicro();
    expect(s1.frames("push"), "nothing goes on a catch-up that lacks the batch").toHaveLength(0);
    expect(session.closeReading().atRisk).toBe(true);

    // The catch-up lacked the batch: the session asks for the server's text
    // and sends the batch again as it was sent.
    const s2 = sockets.at(-1)!;
    expect(s2).not.toBe(s1);
    s2.open();
    s2.frame(DURABLE_HELLO);
    s2.frame(snap("hello", 0, "never-applied.md"));
    await flushMicro();
    expect(pushed(s2)).toEqual(sent);

    s2.frame({ type: "updates", version: 0, updates: sent });
    await flushMicro();
    expect(view.state.doc.toString()).toBe("helloA");
    const r = session.closeReading();
    expect(r.unresolved).toBe(false);
    expect(r.unechoed).toBe(false);
    expect(r.diskOnly).toBe(true);
    expect(r.diskOnlyNarrowable).toBe(false);
    expect(r.atRisk).toBe(true);

    s2.frame({ type: "push-ok", version: sent.length });
    s2.frame({ type: "flush", dirty: false, mtime_ns: "2000000000", size: 6 });
    await flushMicro();
    expect(session.closeReading().atRisk).toBe(false);
    cleanup();
    releaseDocSession(tab.id);
  });

  test("a file's removal that waited for the retired socket's answer to the push goes with the socket at the replacement", async () => {
    const path = "removed-waiting.md";
    resetLayout([harnessFileTab({ id: `tab-${path}`, path, content: "hello", saved: "hello", mode: "source" })]);
    const tab = readTab(`tab-${path}`)!;
    const session = acquireDocSession(tab)!;
    const mounted = mountEditor(tab, session);
    await flushMicro();
    const s0 = sockets.at(-1)!;
    s0.open();
    s0.frame({ type: "hello" });
    s0.frame(snap("hello", 0, path));
    await flushMicro();
    typeAtEnd(mounted.view, "A");
    await flushMicro();
    expect(s0.frames("push")).toHaveLength(1);
    s0.frame({ type: "removed" });
    await flushMicro();
    expect(readTab(tab.id)!.fileMissing).toBeNull();

    emitReplaced();
    expect(readTab(tab.id)!.fileMissing).not.toBeNull();
    expect(readTab(tab.id)!.unresolvedLivePush).toBe(true);
    mounted.cleanup();
    releaseDocSession(tab.id);
  });
});

describe("what a close reads of a document session", () => {
  test("an exact echo on a socket whose hello names durable-ack reads narrowable while its push-ok is held past 2 s", async () => {
    const { tab, session, s0, view, cleanup } = await openAttachedBoundDoc("durable-echo.md", "hello", DURABLE_HELLO);
    typeAtEnd(view, "A");
    await flushMicro();
    const sent = pushed(s0);
    expect(session.closeReading().atRisk).toBe(true);

    s0.frame({ type: "updates", version: 0, updates: sent });
    await vi.advanceTimersByTimeAsync(2_500);
    const r = session.closeReading();
    expect(r.durable).toBe(true);
    expect(r.unechoed).toBe(false);
    expect(r.unresolved).toBe(false);
    expect(r.diskOnly).toBe(true);
    expect(r.diskOnlyNarrowable).toBe(true);
    expect(r.echoProof).toMatchObject({
      clientId: sent[0]!.clientID,
      from: 0,
      to: sent.length,
      baseVersion: 0,
      lifetime: tab.tabLifetimeId,
      afterHello: true,
    });
    expect(r.echoProof?.socket).toBe(s0);
    expect(r.atRisk).toBe(false);
    expect(session.settledNow()).toBe("settled");

    // The answer that comes at last forgets the batch and keeps its proof.
    s0.frame({ type: "push-ok", version: sent.length });
    await flushMicro();
    const after = session.closeReading();
    expect(after.echoProof).toEqual(r.echoProof);
    expect(after.diskOnly).toBe(true);
    expect(after.atRisk).toBe(false);

    // Newer edits sent after it are not what it proves.
    typeAtEnd(view, "B");
    await flushMicro();
    expect(s0.frames("push")).toHaveLength(2);
    const sending = session.closeReading();
    expect(sending.echoProof).toBeNull();
    expect(sending.atRisk).toBe(true);
    cleanup();
    releaseDocSession(tab.id);
  });

  test("the same exact echo on a socket that named no capability stays at risk until the server says the file holds it", async () => {
    const { tab, session, s0, view, cleanup } = await openAttachedBoundDoc("plain-echo.md");
    typeAtEnd(view, "A");
    await flushMicro();
    const sent = pushed(s0);
    s0.frame({ type: "updates", version: 0, updates: sent });
    s0.frame({ type: "push-ok", version: sent.length });
    await vi.advanceTimersByTimeAsync(2_500);
    let r = session.closeReading();
    expect(r.durable).toBe(false);
    expect(r.unechoed).toBe(false);
    expect(r.diskOnly).toBe(true);
    expect(r.diskOnlyNarrowable).toBe(false);
    expect(r.atRisk).toBe(true);

    s0.frame({ type: "flush", dirty: false, mtime_ns: "2000000000", size: 6 });
    await flushMicro();
    r = session.closeReading();
    expect(r.diskOnly).toBe(false);
    expect(r.atRisk).toBe(false);
    cleanup();
    releaseDocSession(tab.id);
  });

  test("a push never echoed stays at risk however long its answer is held, and a wait on it ends at its deadline with its timer gone", async () => {
    const { tab, session, s0, view, cleanup } = await openAttachedBoundDoc("never-echoed.md", "hello", DURABLE_HELLO);
    typeAtEnd(view, "A");
    await flushMicro();
    expect(s0.frames("push")).toHaveLength(1);
    await vi.advanceTimersByTimeAsync(2_500);
    const r = session.closeReading();
    expect(r.unechoed).toBe(true);
    expect(r.unresolved).toBe(true);
    expect(r.echoProof).toBeNull();
    expect(r.atRisk).toBe(true);
    expect(session.settledNow()).toBeNull();

    const timers = vi.getTimerCount();
    const wait = session.whenSettled(Date.now() + 2_000);
    expect(vi.getTimerCount()).toBe(timers + 1);
    await vi.advanceTimersByTimeAsync(2_000);
    await expect(wait).resolves.toBe("deadline");
    expect(vi.getTimerCount()).toBe(timers);
    cleanup();
    releaseDocSession(tab.id);
  });

  test("a replacement drops the echo proof: an echo with the disk dirty is narrowable on its own socket only, and a failed write never is", async () => {
    const { tab, session, s0, view, cleanup } = await openAttachedBoundDoc("echo-dirty.md", "hello", DURABLE_HELLO);
    typeAtEnd(view, "A");
    await flushMicro();
    const sent = pushed(s0);
    s0.frame({ type: "updates", version: 0, updates: sent });
    await flushMicro();
    expect(session.closeReading().atRisk).toBe(false);

    emitReplaced();
    let r = session.closeReading();
    expect(r.echoProof).toBeNull();
    expect(r.durable).toBe(false);
    expect(r.writeError).toBe(false);
    expect(r.diskOnly).toBe(true);
    expect(r.diskOnlyNarrowable).toBe(false);
    expect(r.atRisk).toBe(true);

    // The new socket names the capability, and its snapshot holds the batch
    // with the disk still behind: the mark the old socket's echo raised is
    // not that socket's to narrow.
    const s1 = sockets.at(-1)!;
    s1.open();
    s1.frame(DURABLE_HELLO);
    s1.frame({ ...snap("helloA", 1, "echo-dirty.md"), dirty: true });
    await flushMicro();
    r = session.closeReading();
    expect(r.durable).toBe(true);
    expect(r.diskOnlyNarrowable).toBe(false);
    expect(r.atRisk).toBe(true);
    s1.frame({ type: "flush", dirty: false, mtime_ns: "2000000000", size: 6 });
    await flushMicro();
    expect(session.closeReading().atRisk).toBe(false);
    cleanup();
    releaseDocSession(tab.id);

    // A write the server failed is at risk on the socket the echo came on.
    sockets.length = 0;
    const failed = await openAttachedBoundDoc("echo-failed-write.md", "hello", DURABLE_HELLO);
    typeAtEnd(failed.view, "A");
    await flushMicro();
    failed.s0.frame({ type: "updates", version: 0, updates: pushed(failed.s0) });
    failed.s0.frame({ type: "flush", dirty: true, error: "disk full" });
    await flushMicro();
    r = failed.session.closeReading();
    expect(r.durable).toBe(true);
    expect(r.echoProof).not.toBeNull();
    expect(r.writeError).toBe(true);
    expect(r.diskOnlyNarrowable).toBe(false);
    expect(r.atRisk).toBe(true);
    failed.cleanup();
    releaseDocSession(failed.tab.id);
  });

  test("a write the server failed keeps the session at risk after the tab's unsaved mark is ended another way", async () => {
    const { tab, session, s0, view, cleanup } = await openAttachedBoundDoc("failed-write-chosen.md", "hello", DURABLE_HELLO);
    typeAtEnd(view, "A");
    await flushMicro();
    s0.frame({ type: "updates", version: 0, updates: pushed(s0) });
    s0.frame({ type: "push-ok", version: 1 });
    s0.frame({ type: "flush", dirty: true, error: "disk full" });
    await flushMicro();
    // The person takes a text through a path of the tab's own, which ends
    // the mark and says nothing of the server's write.
    endUnsavedMark(tab, "chosen");
    const r = session.closeReading();
    expect(r.writeError).toBe(true);
    expect(r.diskOnlyNarrowable).toBe(true);
    expect(r.atRisk).toBe(true);
    cleanup();
    releaseDocSession(tab.id);
  });

  test("a wait ends when the person takes the server's text at a first-attach question, with no frame behind it", async () => {
    const path = "choice-reload.md";
    resetLayout([harnessFileTab({ id: `tab-${path}`, path, content: "hello mine", saved: "hello", mode: "source" })]);
    const tab = readTab(`tab-${path}`)!;
    const session = acquireDocSession(tab)!;
    const mounted = mountEditor(tab, session);
    await flushMicro();
    const s0 = sockets.at(-1)!;
    s0.open();
    s0.frame({ type: "hello" });
    s0.frame(snap("hello theirs", 0, path));
    await flushMicro();
    expect(session.closeReading().firstAttachChoice).toBe(true);
    let outcome: string | null = null;
    void session.whenSettled(Date.now() + 2_000).then((o) => { outcome = o; });
    await flushMicro();
    expect(outcome).toBeNull();

    expect(session.chooseFirstAttach("reload")).toBe(true);
    await flushMicro();
    expect(session.closeReading().atRisk).toBe(false);
    expect(outcome).toBe("settled");
    mounted.cleanup();
    releaseDocSession(tab.id);
  });

  test("a wait ends when the person takes the server's text at a question that holds the tab's unsaved mark, with no editor and no frame behind it", async () => {
    const { tab, session, s0, view, cleanup } = await openAttachedBoundDoc("choice-mark.md");
    typeAtEnd(view, "A");
    await flushMicro();
    const sent = pushed(s0);
    // The editor goes before the echo, and another writer's update moves the
    // server past the batch's text: its answer finds the tab's text, which
    // no editor carries, behind the server's and holds it for a choice.
    cleanup();
    s0.frame({ type: "updates", version: 0, updates: sent });
    s0.frame({ type: "updates", version: sent.length, updates: [{ clientID: "peer", changes: [[0, "Z"], 6] }] });
    s0.frame({ type: "push-ok", version: sent.length });
    s0.frame({ type: "flush", dirty: false, mtime_ns: "2000000000", size: 7 });
    await flushMicro();
    expect(session.closeReading().firstAttachChoice).toBe(true);
    expect(tab.unresolvedLiveSave).toBe(true);
    let outcome: string | null = null;
    void session.whenSettled(Date.now() + 2_000).then((o) => { outcome = o; });
    await flushMicro();
    expect(outcome).toBeNull();

    expect(session.chooseFirstAttach("reload")).toBe(true);
    await flushMicro();
    expect(tab.unresolvedLiveSave).toBe(false);
    expect(session.closeReading().atRisk).toBe(false);
    expect(outcome).toBe("settled");
    releaseDocSession(tab.id);
  });

  test("a first-attach question keeps the session at risk though the tab's text is the server's and no mark stands", async () => {
    const path = "choice-only.md";
    resetLayout([harnessFileTab({ id: `tab-${path}`, path, content: "hello", saved: "hello", mode: "source" })]);
    const tab = readTab(`tab-${path}`)!;
    // The editor's first commit at the snapshot throws, so the tab cannot
    // say its input was taken in, and the session asks; later commits go.
    let commits = 0;
    const commit = (): void => {
      if (commits++ === 0) throw new Error("editor commit failed");
    };
    const unregister = registerPendingEditFlush(tab.id, {
      send: commit,
      hold: () => {
        commit();
        return false;
      },
    });
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const session = acquireDocSession(tab)!;
    const mounted = mountEditor(tab, session);
    await flushMicro();
    const s0 = sockets.at(-1)!;
    s0.open();
    s0.frame({ type: "hello" });
    s0.frame(snap("hello", 0, path));
    await flushMicro();
    const r = session.closeReading();
    expect(r.firstAttachChoice).toBe(true);
    expect(r.unechoed).toBe(false);
    expect(r.unresolved).toBe(false);
    expect(r.diskOnly).toBe(false);
    expect(r.discardFence).toBe(false);
    expect(r.atRisk).toBe(true);
    unregister();
    warn.mockRestore();
    mounted.cleanup();
    releaseDocSession(tab.id);
  });

  test("an echo on a new durable socket does not narrow a landed push whose echo came on the socket before it", async () => {
    const { tab, session, s0, view, cleanup } = await openAttachedBoundDoc("landed-before.md", "hello", DURABLE_HELLO);
    typeAtEnd(view, "A");
    await flushMicro();
    const first = pushed(s0);
    s0.frame({ type: "updates", version: 0, updates: first });
    s0.frame({ type: "push-ok", version: first.length });
    await flushMicro();
    expect(session.closeReading().atRisk).toBe(false);

    emitReplaced();
    const s1 = sockets.at(-1)!;
    s1.open();
    s1.frame(DURABLE_HELLO);
    s1.frame({ type: "conflict", active: false });
    s1.frame({ type: "flush", dirty: true });
    await flushMicro();
    expect(tab.unresolvedLiveSave).toBe(false);

    typeAtEnd(view, "B");
    await flushMicro();
    const second = pushed(s1);
    s1.frame({ type: "updates", version: first.length, updates: second });
    await flushMicro();
    let r = session.closeReading();
    expect(r.durable).toBe(true);
    expect(r.echoProof?.socket).toBe(s1);
    expect(r.unechoed).toBe(false);
    expect(r.unresolved).toBe(false);
    expect(r.writeError).toBe(false);
    expect(r.diskOnly).toBe(true);
    expect(r.diskOnlyNarrowable).toBe(false);
    expect(r.atRisk).toBe(true);

    s1.frame({ type: "flush", dirty: false, mtime_ns: "2000000000", size: 7 });
    await flushMicro();
    r = session.closeReading();
    expect(r.diskOnly).toBe(false);
    expect(r.atRisk).toBe(false);
    cleanup();
    releaseDocSession(tab.id);
  });

  test("a mark that stood before a push was left unanswered is not narrowed by that push's echo", async () => {
    const path = "marked-before.md";
    const t = harnessFileTab({ id: `tab-${path}`, path, content: "hello", saved: "hello", mode: "source" });
    t.unresolvedLiveSave = true;
    t.saveError = "Save unconfirmed: the server has not said the file holds this text";
    resetLayout([t]);
    const tab = readTab(t.id)!;
    const session = acquireDocSession(tab)!;
    const mounted = mountEditor(tab, session);
    await flushMicro();
    const s0 = sockets.at(-1)!;
    s0.open();
    s0.frame(DURABLE_HELLO);
    s0.frame({ ...snap("hello", 0, path), dirty: true });
    await flushMicro();
    expect(tab.unresolvedLiveSave).toBe(true);

    typeAtEnd(mounted.view, "A");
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
    expect(r.echoProof?.socket).toBe(s1);
    expect(r.unresolved).toBe(false);
    expect(r.unechoed).toBe(false);
    expect(r.firstAttachChoice).toBe(false);
    expect(r.writeError).toBe(false);
    expect(r.diskOnly).toBe(true);
    expect(r.diskOnlyNarrowable).toBe(false);
    expect(r.atRisk).toBe(true);
    mounted.cleanup();
    releaseDocSession(tab.id);
  });

  test("a push an ended session of the tab left unwritten is not narrowed by the next session's echo", async () => {
    const path = "left-by-earlier.md";
    resetLayout([harnessFileTab({ id: `tab-${path}`, path, content: "hello", saved: "hello", mode: "source" })]);
    const tab = readTab(`tab-${path}`)!;
    const first = acquireDocSession(tab)!;
    const firstEditor = mountEditor(tab, first);
    await flushMicro();
    const s0 = sockets.at(-1)!;
    s0.open();
    s0.frame(DURABLE_HELLO);
    s0.frame(snap("hello", 0, path));
    await flushMicro();
    typeAtEnd(firstEditor.view, "A");
    await flushMicro();
    const sent = pushed(s0);
    s0.frame({ type: "updates", version: 0, updates: sent });
    s0.frame({ type: "push-ok", version: sent.length });
    await flushMicro();
    firstEditor.cleanup();
    releaseDocSession(tab.id, { immediate: true });

    const next = acquireDocSession(readTab(tab.id)!)!;
    const nextEditor = mountEditor(readTab(tab.id)!, next);
    await flushMicro();
    const s1 = sockets.at(-1)!;
    s1.open();
    s1.frame(DURABLE_HELLO);
    s1.frame({ ...snap("helloA", 1, path), dirty: true });
    await flushMicro();
    typeAtEnd(nextEditor.view, "B");
    await flushMicro();
    const more = pushed(s1);
    s1.frame({ type: "updates", version: 1, updates: more });
    await flushMicro();
    const r = next.closeReading();
    expect(r.echoProof?.socket).toBe(s1);
    expect(r.unechoed).toBe(false);
    expect(r.unresolved).toBe(false);
    expect(r.diskOnly).toBe(true);
    expect(r.diskOnlyNarrowable).toBe(false);
    expect(r.atRisk).toBe(true);
    nextEditor.cleanup();
    releaseDocSession(tab.id);
  });

  test("an echo that came before its socket's hello is no proof, whatever that hello names", async () => {
    const { tab, session, view, cleanup } = await openAttachedBoundDoc("echo-before-hello.md", "hello", DURABLE_HELLO);
    emitReplaced();
    const s1 = sockets.at(-1)!;
    s1.open();
    s1.frame(snap("hello", 0, "echo-before-hello.md"));
    await flushMicro();
    typeAtEnd(view, "A");
    await flushMicro();
    s1.frame({ type: "updates", version: 0, updates: pushed(s1) });
    s1.frame(DURABLE_HELLO);
    await flushMicro();
    const r = session.closeReading();
    expect(r.durable).toBe(true);
    expect(r.echoProof?.afterHello).toBe(false);
    expect(r.unechoed).toBe(false);
    expect(r.unresolved).toBe(true);
    expect(r.diskOnlyNarrowable).toBe(false);
    expect(r.atRisk).toBe(true);

    // A later batch proved after the hello says nothing of the one before it.
    s1.frame({ type: "push-ok", version: 1 });
    typeAtEnd(view, "B");
    await flushMicro();
    s1.frame({ type: "updates", version: 1, updates: pushed(s1, 1) });
    await flushMicro();
    const later = session.closeReading();
    expect(later.echoProof?.afterHello).toBe(true);
    expect(later.unresolved).toBe(false);
    expect(later.diskOnlyNarrowable).toBe(false);
    expect(later.atRisk).toBe(true);
    cleanup();
    releaseDocSession(tab.id);
  });

  test("the same text from another writer is no proof of this window's push", async () => {
    const { tab, session, s0, view, cleanup } = await openAttachedBoundDoc("same-text.md", "hello", DURABLE_HELLO);
    typeAtEnd(view, "A");
    await flushMicro();
    const sent = pushed(s0);
    // Another writer's update makes the server's text the one this push
    // would have made.
    s0.frame({ type: "updates", version: 0, updates: [{ clientID: "peer", changes: sent[0]!.changes }] });
    await flushMicro();
    const r = session.closeReading();
    expect(r.echoProof).toBeNull();
    expect(r.unechoed).toBe(true);
    expect(r.diskOnlyNarrowable).toBe(false);
    expect(r.atRisk).toBe(true);
    cleanup();
    releaseDocSession(tab.id);
  });

  test("with no editor carrying the text, a batch on the wire stays unechoed though another writer's update makes the server's text the tab's", async () => {
    const { tab, session, s0, view, cleanup } = await openAttachedBoundDoc("same-text-unbound.md", "hello", DURABLE_HELLO);
    typeAtEnd(view, "A");
    await flushMicro();
    const sent = pushed(s0);
    cleanup();
    s0.frame({ type: "updates", version: 0, updates: [{ clientID: "peer", changes: sent[0]!.changes }] });
    await flushMicro();
    expect(tab.content).toBe("helloA");
    expect(session.heardAt()?.version).toBe(1);
    const r = session.closeReading();
    expect(r.echoProof).toBeNull();
    expect(r.unechoed).toBe(true);
    expect(r.atRisk).toBe(true);
    releaseDocSession(tab.id);
  });

  test("a stale answer naming an update not yet heard keeps the session at risk though the batch's own echo came on a durable socket", async () => {
    const { tab, session, s0, view, cleanup } = await openAttachedBoundDoc("stale-after-echo.md", "hello", DURABLE_HELLO);
    typeAtEnd(view, "A");
    await flushMicro();
    const sent = pushed(s0);
    s0.frame({ type: "updates", version: 0, updates: sent });
    await flushMicro();
    expect(session.closeReading().atRisk).toBe(false);

    s0.frame({ type: "push-stale", version: sent.length + 1 });
    await flushMicro();
    let r = session.closeReading();
    expect(r.staleLatch).toBe(true);
    expect(r.unechoed).toBe(false);
    expect(r.unresolved).toBe(false);
    expect(r.diskOnlyNarrowable).toBe(true);
    expect(r.atRisk).toBe(true);

    // The update it named comes, and the latch with it ends.
    s0.frame({ type: "updates", version: sent.length, updates: [{ clientID: "peer", changes: [[0, "Z"], 6] }] });
    await flushMicro();
    r = session.closeReading();
    expect(r.staleLatch).toBe(false);
    cleanup();
    releaseDocSession(tab.id);
  });

  test("a conflict the server holds with the disk keeps the session at risk though nothing of this window's is unsent, and a wait on it ends when the conflict and the server's write end", async () => {
    const { tab, session, s0, cleanup } = await openAttachedBoundDoc("conflict-only.md", "hello", DURABLE_HELLO);
    s0.frame({ type: "conflict", active: true });
    await flushMicro();
    const r = session.closeReading();
    expect(r.conflict).toBe(true);
    expect(r.unechoed).toBe(false);
    expect(r.unresolved).toBe(false);
    expect(r.writeError).toBe(false);
    expect(r.diskOnly).toBe(false);
    expect(r.atRisk).toBe(true);
    let outcome: string | null = null;
    void session.whenSettled(Date.now() + 2_000).then((o) => { outcome = o; });
    await flushMicro();
    expect(outcome).toBeNull();

    s0.frame({ type: "conflict", active: false });
    s0.frame({ type: "flush", dirty: false, mtime_ns: "2000000000", size: 5 });
    await flushMicro();
    expect(outcome).toBe("settled");
    cleanup();
    releaseDocSession(tab.id);
  });

  test("a hello whose caps is not an array naming durable-ack says nothing durable", async () => {
    const cases: [string, unknown][] = [
      ["a string", "durable-ack"],
      ["an object", { "durable-ack": true }],
      ["an array without it", ["lineage"]],
      ["null", null],
      ["absent", undefined],
    ];
    for (const [i, [name, caps]] of cases.entries()) {
      sockets.length = 0;
      const hello = caps === undefined ? { type: "hello" } : { type: "hello", caps };
      const { tab, session, s0, view, cleanup } = await openAttachedBoundDoc(`caps-${i}.md`, "hello", hello);
      typeAtEnd(view, "A");
      await flushMicro();
      s0.frame({ type: "updates", version: 0, updates: pushed(s0) });
      await flushMicro();
      const r = session.closeReading();
      expect(r.durable, name).toBe(false);
      expect(r.echoProof, name).not.toBeNull();
      expect(r.diskOnlyNarrowable, name).toBe(false);
      expect(r.atRisk, name).toBe(true);
      cleanup();
      releaseDocSession(tab.id);
    }
  });

  test("with nothing at risk the wait is answered now and sets no timer", async () => {
    const { tab, session, cleanup } = await openAttachedBoundDoc("nothing-pending.md");
    expect(session.settledNow()).toBe("settled");
    const timers = vi.getTimerCount();
    const wait = session.whenSettled(Date.now() + 2_000);
    expect(vi.getTimerCount()).toBe(timers);
    await expect(wait).resolves.toBe("settled");
    cleanup();
    releaseDocSession(tab.id);
  });

  test("a wait ends settled at the exact echo on a durable socket and releases its timer", async () => {
    const { tab, session, s0, view, cleanup } = await openAttachedBoundDoc("wait-echo.md", "hello", DURABLE_HELLO);
    typeAtEnd(view, "A");
    await vi.advanceTimersByTimeAsync(500);
    const timers = vi.getTimerCount();
    let outcome: string | null = null;
    void session.whenSettled(Date.now() + 2_000).then((o) => { outcome = o; });
    expect(vi.getTimerCount()).toBe(timers + 1);
    s0.frame({ type: "updates", version: 0, updates: pushed(s0) });
    await flushMicro();
    expect(outcome).toBe("settled");
    expect(vi.getTimerCount()).toBe(timers);
    cleanup();
    releaseDocSession(tab.id);
  });

  test("an edit typed while no socket carries it is at risk though no push is in doubt", async () => {
    const { tab, session, s0, view, cleanup } = await openAttachedBoundDoc("typed-offline.md", "hello", DURABLE_HELLO);
    s0.drop();
    typeAtEnd(view, "A");
    await flushMicro();
    expect(s0.frames("push")).toHaveLength(0);
    const r = session.closeReading();
    expect(r.unechoed).toBe(true);
    expect(r.unresolved).toBe(false);
    expect(r.diskOnly).toBe(false);
    expect(r.atRisk).toBe(true);
    cleanup();
    releaseDocSession(tab.id);
  });

  test("a transport down at the start answers down without waiting", async () => {
    const { tab, session, s0, view, cleanup } = await openAttachedBoundDoc("down-at-start.md");
    typeAtEnd(view, "A");
    await flushMicro();
    s0.drop();
    expect(session.settledNow()).toBe("down");
    const timers = vi.getTimerCount();
    const wait = session.whenSettled(Date.now() + 2_000);
    expect(vi.getTimerCount()).toBe(timers);
    await expect(wait).resolves.toBe("down");
    cleanup();
    releaseDocSession(tab.id);
  });

  test("a wait across a replacement keeps waiting on the redial and past the resend's exact echo on the new durable socket, while the unsaved mark the replacement left stands, and ends settled at the flush that writes the text", async () => {
    const { tab, session, s0, view, cleanup } = await openAttachedBoundDoc("wait-replaced.md", "hello", DURABLE_HELLO);
    typeAtEnd(view, "A");
    await vi.advanceTimersByTimeAsync(500);
    const sent = pushed(s0);
    let outcome: string | null = null;
    void session.whenSettled(Date.now() + 2_000).then((o) => { outcome = o; });

    emitReplaced();
    await flushMicro();
    expect(outcome).toBeNull();
    expect(tab.unresolvedLiveSave).toBe(true);

    const s1 = sockets.at(-1)!;
    s1.open();
    s1.frame(DURABLE_HELLO);
    s1.frame(snap("hello", 0, "wait-replaced.md"));
    await flushMicro();
    expect(pushed(s1)).toEqual(sent);
    expect(outcome).toBeNull();
    s1.frame({ type: "updates", version: 0, updates: sent });
    await flushMicro();
    const r = session.closeReading();
    expect(r.echoProof?.socket).toBe(s1);
    expect(r.unresolved).toBe(false);
    expect(tab.unresolvedLiveSave).toBe(true);
    expect(outcome).toBeNull();

    s1.frame({ type: "push-ok", version: sent.length });
    s1.frame({ type: "flush", dirty: false, mtime_ns: "2000000000", size: 6 });
    await flushMicro();
    expect(outcome).toBe("settled");
    cleanup();
    releaseDocSession(tab.id);
  });

  test("a wait reads a resume only once its closing frames are taken: the echo in its catch-up does not end it while the conflict after it stands", async () => {
    const { tab, session, s0, view, cleanup } = await openAttachedBoundDoc("resume-conflict.md", "hello", DURABLE_HELLO);
    typeAtEnd(view, "A");
    await flushMicro();
    const sent = pushed(s0);
    emitReplaced();
    const s1 = sockets.at(-1)!;
    s1.open();
    s1.frame(DURABLE_HELLO);
    let outcome: string | null = null;
    void session.whenSettled(Date.now() + 2_000).then((o) => { outcome = o; });

    s1.frame({ type: "updates", version: 0, updates: sent });
    s1.frame({ type: "conflict", active: true });
    s1.frame({ type: "flush", dirty: true });
    await flushMicro();
    expect(s1.frames("push"), "the catch-up settled the batch as landed").toHaveLength(0);
    expect(session.closeReading().conflict).toBe(true);
    expect(outcome).toBeNull();

    s1.frame({ type: "conflict", active: false });
    s1.frame({ type: "flush", dirty: false, mtime_ns: "2000000000", size: 6 });
    await flushMicro();
    expect(outcome).toBe("settled");
    cleanup();
    releaseDocSession(tab.id);
  });

  test("a wait is not answered down while a replacement's redial is being made, even where the dial holds the tab's text for a choice", async () => {
    const { tab, session, s0, view, cleanup } = await openAttachedBoundDoc("dial-whole.md", "hello", DURABLE_HELLO);
    typeAtEnd(view, "A");
    await flushMicro();
    const sent = pushed(s0);
    // The editor goes before the echo, and another writer's update moves the
    // server past the text the batch made: the redial finds the batch landed
    // and holds the tab's text, which no editor carries, for a choice.
    cleanup();
    s0.frame({ type: "updates", version: 0, updates: sent });
    s0.frame({ type: "updates", version: sent.length, updates: [{ clientID: "peer", changes: [[0, "Z"], 6] }] });
    await flushMicro();
    let outcome: string | null = null;
    void session.whenSettled(Date.now() + 2_000).then((o) => { outcome = o; });
    await flushMicro();
    expect(outcome).toBeNull();

    emitReplaced();
    await flushMicro();
    expect(s0.closedByClient).toBe(true);
    const s1 = sockets.at(-1)!;
    expect(s1).not.toBe(s0);
    expect(tab.unresolvedLiveSave).toBe(true);
    expect(session.closeReading().atRisk).toBe(true);
    expect(outcome, "a redial is running").toBeNull();
    expect(session.settledNow()).toBeNull();

    await vi.advanceTimersByTimeAsync(2_000);
    expect(outcome).toBe("deadline");
    releaseDocSession(tab.id);
  });

  test("an aborted wait answers aborted and leaves no timer behind", async () => {
    const { tab, session, view, cleanup } = await openAttachedBoundDoc("wait-aborted.md");
    typeAtEnd(view, "A");
    await vi.advanceTimersByTimeAsync(500);
    const timers = vi.getTimerCount();
    const abort = new AbortController();
    const wait = session.whenSettled(Date.now() + 2_000, abort.signal);
    abort.abort();
    await expect(wait).resolves.toBe("aborted");
    expect(vi.getTimerCount()).toBe(timers);
    cleanup();
    releaseDocSession(tab.id);
  });

  test("a wait lets go of its signal at its end, and a signal already aborted or a deadline already passed answers at once with no timer", async () => {
    const { tab, session, view, cleanup } = await openAttachedBoundDoc("wait-signal.md");
    typeAtEnd(view, "A");
    await vi.advanceTimersByTimeAsync(500);
    expect(session.settledNow()).toBeNull();
    const abort = new AbortController();
    const add = vi.spyOn(abort.signal, "addEventListener");
    const remove = vi.spyOn(abort.signal, "removeEventListener");
    const wait = session.whenSettled(Date.now() + 1_000, abort.signal);
    await vi.advanceTimersByTimeAsync(1_000);
    await expect(wait).resolves.toBe("deadline");
    expect(add).toHaveBeenCalledTimes(1);
    expect(remove).toHaveBeenCalledWith("abort", add.mock.calls[0]![1]);

    const timers = vi.getTimerCount();
    abort.abort();
    await expect(session.whenSettled(Date.now() + 1_000, abort.signal)).resolves.toBe("aborted");
    await expect(session.whenSettled(Date.now() - 1)).resolves.toBe("deadline");
    expect(vi.getTimerCount()).toBe(timers);
    cleanup();
    releaseDocSession(tab.id);
  });

  test("a signal already aborted or a deadline already passed answers before any timer runs, and arms none", async () => {
    const { tab, session, view, cleanup } = await openAttachedBoundDoc("wait-passed.md");
    typeAtEnd(view, "A");
    await vi.advanceTimersByTimeAsync(500);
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
    cleanup();
    releaseDocSession(tab.id);
  });
});
