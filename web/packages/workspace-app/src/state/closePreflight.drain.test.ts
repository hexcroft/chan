// @vitest-environment jsdom
//
// The close controller's drain over a live document session: it waits on
// the session only while an edit of this window is still unconfirmed and a
// transport can still answer, within the request's `drainMs` from receipt
// (or 2000 ms from the person's gesture), ends at the exact echo, takes no
// timer when nothing is pending, and releases its wait when a newer request
// takes over.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { EditorState } from "@codemirror/state";
import { EditorView } from "@codemirror/view";

import { fakeHost, microtasks, type FakeHost } from "../__tests__/closePreflightHost";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { setSocketFactory } from "../api/transport";
import { resetClosePreflightForTests, startClosePreflight, closeDocumentId, beginWindowClose } from "./closePreflight.svelte";
import { acquireDocSession, releaseDocSession, resetDocSyncForTests, type DocSession } from "./docSync.svelte";
import type { FileTab } from "./tabs.svelte";

class FakeSocket {
  readyState = 0;
  sent: string[] = [];
  onopen: (() => void) | null = null;
  onmessage: ((e: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  constructor(readonly url: string) {
    sockets.push(this);
  }
  send(s: string): void {
    this.sent.push(s);
  }
  close(): void {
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
  pushes(): Array<{ updates: unknown[] }> {
    return this.sent.map((s) => JSON.parse(s) as { type: string; updates: unknown[] }).filter((f) => f.type === "push");
  }
}

const sockets: FakeSocket[] = [];
let host: FakeHost;
let cleanup: (() => void) | null = null;

beforeEach(() => {
  vi.useFakeTimers();
  sockets.length = 0;
  localStorage.setItem("chan.docsync", "1");
  setSocketFactory((url) => new FakeSocket(url) as unknown as WebSocket);
  resetDocSyncForTests();
});

afterEach(() => {
  resetClosePreflightForTests();
  cleanup?.();
  cleanup = null;
  resetDocSyncForTests();
  setSocketFactory(null);
  host?.remove();
  resetLayout([]);
  vi.useRealTimers();
  vi.restoreAllMocks();
});

/// A document tab in the layout with a bound editor and an attached session
/// on an open socket whose `hello` is `hello`.
async function attached(hello: unknown = { type: "hello" }): Promise<{ tab: FileTab; session: DocSession; socket: FakeSocket; view: EditorView }> {
  resetLayout([fileTab({ id: "t1", path: "notes/a.md", content: "hello", saved: "hello", savedMtimeNs: "1000000000", mode: "source" })]);
  const tab = readTab("t1")!;
  const session = acquireDocSession(tab)!;
  const target = document.createElement("div");
  document.body.append(target);
  const view = new EditorView({
    state: EditorState.create({
      doc: tab.content,
      extensions: [session.extension(), EditorView.updateListener.of((u) => u.docChanged && (tab.content = u.state.doc.toString()))],
    }),
    parent: target,
  });
  cleanup = () => {
    view.destroy();
    target.remove();
    releaseDocSession(tab.id);
  };
  await microtasks();
  const socket = sockets.at(-1)!;
  socket.open();
  socket.frame(hello);
  socket.frame({ type: "snapshot", path: "notes/a.md", version: 0, doc: "hello", dirty: false, mtime_ns: "1000000000", size: 5, conflicted: false, cursors: [] });
  await microtasks();
  return { tab, session, socket, view };
}

function typeAtEnd(view: EditorView, text: string): void {
  const pos = view.state.doc.length;
  view.dispatch({ changes: { from: pos, insert: text }, selection: { anchor: pos + text.length } });
}

async function started(): Promise<string> {
  host = fakeHost();
  startClosePreflight();
  await microtasks(40);
  return closeDocumentId()!;
}

function request(documentId: string, requestId: string): void {
  host.request({ requestId, documentId, action: "quit", mode: "report_only", drainMs: 2000, activeTransfer: "none" });
}

describe("the drain over a live session", () => {
  test("waits on an unconfirmed edit until drainMs from receipt, then reports", async () => {
    const { view, session } = await attached();
    const doc = await started();
    typeAtEnd(view, "A");
    await microtasks();
    expect(session.settledNow()).toBeNull();
    request(doc, "r1");
    await vi.advanceTimersByTimeAsync(1_999);
    const before = host.reports().length;
    await vi.advanceTimersByTimeAsync(1);
    await microtasks();

    expect({ before, after: host.reports().length }).toEqual({ before: 0, after: 1 });
  });

  test("ends at the exact echo on a socket that records before it echoes, before the budget", async () => {
    const { view, socket } = await attached({ type: "hello", caps: ["durable-ack"] });
    const doc = await started();
    typeAtEnd(view, "A");
    await microtasks();
    request(doc, "r1");
    await vi.advanceTimersByTimeAsync(300);
    socket.frame({ type: "updates", version: 0, updates: socket.pushes()[0]!.updates });
    await microtasks();

    expect(host.reports().length).toBe(1);
  });

  test("takes no timer when nothing is pending", async () => {
    await attached();
    const doc = await started();
    const timers = vi.getTimerCount();
    request(doc, "r1");
    const during = vi.getTimerCount();
    await microtasks();

    expect({ added: during - timers, reports: host.reports().length }).toEqual({ added: 0, reports: 1 });
  });

  test("does not wait on a transport that is already down", async () => {
    const { view, socket } = await attached();
    const doc = await started();
    typeAtEnd(view, "A");
    await microtasks();
    socket.drop();
    request(doc, "r1");
    await microtasks();

    expect(host.reports().length).toBe(1);
  });

  test("a newer request releases the older one's wait: its timer goes and it never reports", async () => {
    const { view } = await attached();
    const doc = await started();
    typeAtEnd(view, "A");
    await microtasks();
    const timers = vi.getTimerCount();
    request(doc, "r-old");
    const waiting = vi.getTimerCount() - timers;
    host.request({ requestId: "r-new", documentId: doc, action: "quit", mode: "report_only", drainMs: 0, activeTransfer: "none" });
    const released = vi.getTimerCount() - timers;
    await microtasks();
    await vi.advanceTimersByTimeAsync(2_500);

    expect({ waiting, released, reported: host.reports().map((r) => r.requestId) }).toEqual({
      waiting: 1,
      released: 0,
      reported: ["r-new"],
    });
  });

  test("a window close waits 2000 ms from the gesture before it prepares", async () => {
    const { view } = await attached();
    await started();
    host.answer("prepare_window_close", () => null);
    typeAtEnd(view, "A");
    await microtasks();
    expect(beginWindowClose({ source: "red-dot" })).toBe("started");
    await vi.advanceTimersByTimeAsync(1_999);
    const before = host.sent("prepare_window_close").length;
    await vi.advanceTimersByTimeAsync(1);
    await microtasks();

    expect({ before, after: host.sent("prepare_window_close").length }).toEqual({ before: 0, after: 1 });
  });
});
