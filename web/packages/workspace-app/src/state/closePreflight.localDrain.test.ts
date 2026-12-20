// @vitest-environment jsdom
//
// The budget of a tab's or a pane's close for its drain: 2000 ms from when
// the page took the request for the close, which a close asked for from
// outside the page (a pane close from the command line) names as the time
// its request arrived, so the wait it already spent on the way counts.
//
// A document tab with an edit its session has not confirmed gives the drain
// something to wait on; fake timers run the budget.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { EditorState } from "@codemirror/state";
import { EditorView } from "@codemirror/view";

import { microtasks } from "../__tests__/closePreflightHost";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { setSocketFactory } from "../api/transport";
import { beginLocalClose, drainLocalClose, finishLocalClose, resetClosePreflightForTests, type LocalClose } from "./closePreflight.svelte";
import { acquireDocSession, releaseDocSession, resetDocSyncForTests } from "./docSync.svelte";

class FakeSocket {
  readyState = 0;
  onopen: (() => void) | null = null;
  onmessage: ((e: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  constructor(readonly url: string) {
    sockets.push(this);
  }
  send(): void {}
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
}

const sockets: FakeSocket[] = [];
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
  resetLayout([]);
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

/// A document tab whose attached session holds one edit of this window the
/// server has not confirmed: the tab's lifetime.
async function unconfirmed(): Promise<string> {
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
  socket.frame({ type: "hello" });
  socket.frame({ type: "snapshot", path: "notes/a.md", version: 0, doc: "hello", dirty: false, mtime_ns: "1000000000", size: 5, conflicted: false, cursors: [] });
  await microtasks();
  view.dispatch({ changes: { from: 5, insert: "A" }, selection: { anchor: 6 } });
  await microtasks();
  expect(session.settledNow()).toBeNull();
  return tab.tabLifetimeId;
}

/// Starts the drain of `close` and says, at any later moment, whether it
/// has ended.
function draining(close: LocalClose): () => boolean {
  let ended = false;
  void drainLocalClose(close).then(() => (ended = true));
  return () => ended;
}

describe("the drain of a tab's or a pane's close", () => {
  test("begun with a request the page took 1,500 ms ago stops waiting 500 ms later", async () => {
    const lifetime = await unconfirmed();
    const close = beginLocalClose([lifetime], ["pane-test"], Date.now() - 1_500)!;
    const ended = draining(close);
    await vi.advanceTimersByTimeAsync(499);
    const before = ended();
    await vi.advanceTimersByTimeAsync(1);
    await microtasks();

    expect({ before, after: ended() }).toEqual({ before: false, after: true });
    finishLocalClose(close, "restored");
  });

  test("begun now waits its whole 2,000 ms", async () => {
    const lifetime = await unconfirmed();
    const close = beginLocalClose([lifetime], ["pane-test"])!;
    const ended = draining(close);
    await vi.advanceTimersByTimeAsync(1_999);
    const before = ended();
    await vi.advanceTimersByTimeAsync(1);
    await microtasks();

    expect({ before, after: ended() }).toEqual({ before: false, after: true });
    finishLocalClose(close, "restored");
  });
});
