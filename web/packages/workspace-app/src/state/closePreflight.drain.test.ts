// @vitest-environment jsdom
//
// The close controller's drain over a live document session: it waits on
// the session only while an edit of this window is still unconfirmed and a
// transport can still answer, within the request's `drainMs` from receipt
// (or 2000 ms from the person's gesture), ends at the exact echo, takes no
// timer when nothing is pending, and releases its wait when a newer request
// takes over. A tab's close of a live document is drained the same way and
// starts no save of its own: it ends at the exact echo with nothing asked,
// asks at once when the transport is down, and no write of the tab's text
// follows its removal.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { EditorState } from "@codemirror/state";
import { EditorView } from "@codemirror/view";

import { fakeHost, microtasks, type FakeHost } from "../__tests__/closePreflightHost";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import { resetClosePreflightForTests, startClosePreflight, closeDocumentId, beginWindowClose } from "./closePreflight.svelte";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { acquireDocSession, releaseDocSession, resetDocSyncForTests, type DocSession } from "./docSync.svelte";
import { closeTab, isClassicSaveRunning, saveTab, type FileTab } from "./tabs.svelte";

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
  if (confirmState.open) resolveConfirm(false);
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

/// A document tab `id` in the layout with a bound editor and an attached
/// session on an open socket whose `hello` is `hello`.
async function attached(hello: unknown = { type: "hello" }, id = "t1"): Promise<{ tab: FileTab; session: DocSession; socket: FakeSocket; view: EditorView }> {
  resetLayout([fileTab({ id, path: "notes/a.md", content: "hello", saved: "hello", savedMtimeNs: "1000000000", mode: "source" })]);
  const tab = readTab(id)!;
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

describe("a tab's close over a live session", () => {
  const WRITTEN = { mtime: 200, mtime_ns: "200000000000" };
  // Each test names its own tab, so a save one leaves running is never
  // another's.

  /// The session's push of the typed text echoed exactly on a socket that
  /// records before it echoes, with `push-ok` and the flush held back.
  function echo(socket: FakeSocket): void {
    socket.frame({ type: "updates", version: 0, updates: socket.pushes()[0]!.updates });
  }

  test("ends at the exact echo with push-ok held past 2 s: nothing is asked, no save runs and the tab closes", async () => {
    const { view, socket } = await attached({ type: "hello", caps: ["durable-ack"] }, "c1");
    await started();
    const write = vi.spyOn(api, "write").mockResolvedValue(WRITTEN);
    typeAtEnd(view, "A");
    await microtasks();
    const closing = closeTab("pane-test", "c1");
    await vi.advanceTimersByTimeAsync(100);
    const saving = isClassicSaveRunning("c1");
    echo(socket);
    await vi.advanceTimersByTimeAsync(0);
    await microtasks(80);
    const atEcho = { asked: confirmState.open, open: readTab("c1") !== undefined };
    await vi.advanceTimersByTimeAsync(2_100);
    const late = { asked: confirmState.open, open: readTab("c1") !== undefined };
    if (confirmState.open) resolveConfirm(false);
    await closing;

    expect({ saving, atEcho, late, writes: write.mock.calls.length }).toEqual({
      saving: false,
      atEcho: { asked: false, open: false },
      late: { asked: false, open: false },
      writes: 0,
    });
  });

  test("asks at once when the transport is down, and does not say a save is running", async () => {
    const { view, socket } = await attached({ type: "hello" }, "c2");
    await started();
    typeAtEnd(view, "A");
    await microtasks();
    socket.drop();
    const closing = closeTab("pane-test", "c2");
    await microtasks(80);
    const atOnce = { asked: confirmState.open, message: confirmState.open ? confirmState.message : null, saving: isClassicSaveRunning("c2") };
    if (confirmState.open) resolveConfirm(false);
    await vi.advanceTimersByTimeAsync(2_100);
    if (confirmState.open) resolveConfirm(false);
    await closing;

    // The session said why on the tab's save line when its socket dropped.
    expect(atOnce).toEqual({
      asked: true,
      message: "a.md: Save unconfirmed: reconnecting. Your text is still in this tab. Its changes will be lost.",
      saving: false,
    });
  });

  test("leaves no write behind once the tab is gone and its editor is released", async () => {
    const { view, socket } = await attached({ type: "hello", caps: ["durable-ack"] }, "c3");
    await started();
    const write = vi.spyOn(api, "write").mockResolvedValue(WRITTEN);
    typeAtEnd(view, "A");
    await microtasks();
    const closing = closeTab("pane-test", "c3");
    await vi.advanceTimersByTimeAsync(100);
    echo(socket);
    await vi.advanceTimersByTimeAsync(2_100);
    // Close without saving, where the close asked.
    if (confirmState.open) resolveConfirm(true);
    await closing;
    const removed = readTab("c3") === undefined;
    cleanup?.();
    cleanup = null;
    await vi.advanceTimersByTimeAsync(10_000);
    await microtasks(80);

    expect({ removed, writes: write.mock.calls.map((c) => c[0]) }).toEqual({ removed: true, writes: [] });
  });

  test("a save waiting on the session's flush writes nothing once its tab has closed", async () => {
    const { view, socket } = await attached({ type: "hello", caps: ["durable-ack"] }, "c4");
    const write = vi.spyOn(api, "write").mockResolvedValue(WRITTEN);
    typeAtEnd(view, "A");
    await microtasks();
    echo(socket);
    await microtasks();
    const saving = saveTab(readTab("c4")!).catch(() => {});
    await microtasks();
    const waiting = isClassicSaveRunning("c4");
    await closeTab("pane-test", "c4", { force: true });
    cleanup?.();
    cleanup = null;
    await vi.advanceTimersByTimeAsync(10_000);
    await saving;

    expect({ waiting, removed: readTab("c4") === undefined, writes: write.mock.calls.map((c) => c[0]) }).toEqual({
      waiting: true,
      removed: true,
      writes: [],
    });
  });

  test("a save waiting on the session's flush is written by the classic path when the session is released and the tab stays", async () => {
    const { view, socket } = await attached({ type: "hello", caps: ["durable-ack"] }, "c5");
    const write = vi.spyOn(api, "write").mockResolvedValue(WRITTEN);
    typeAtEnd(view, "A");
    await microtasks();
    echo(socket);
    await microtasks();
    const saving = saveTab(readTab("c5")!).catch(() => {});
    await microtasks();
    releaseDocSession("c5", { immediate: true });
    await vi.advanceTimersByTimeAsync(10_000);
    await saving;

    expect({ open: readTab("c5") !== undefined, writes: write.mock.calls.map((c) => [c[0], c[1]]) }).toEqual({
      open: true,
      writes: [["notes/a.md", "helloA"]],
    });
  });
});
