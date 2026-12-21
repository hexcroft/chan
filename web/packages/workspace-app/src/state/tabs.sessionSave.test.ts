// @vitest-environment jsdom
//
// A save and the tab's live session. A save asked for on a tab a live
// session holds waits on that session and writes through no request of its
// own, so a close of the tab reads the session for it: once the session's
// exact echo came, a save still waiting on the flush neither holds the close
// nor makes it ask, and a close of the window that names the tab for edits
// the session has not confirmed does not say a save is still running, as it
// does once the save's own request is out. And a classic write that is out
// for a path keeps a tab on that path from taking a live session until it
// answers, also where the tab that sent it closed and the file was opened
// again meanwhile.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { EditorState } from "@codemirror/state";
import { EditorView } from "@codemirror/view";

import { deferred, fakeHost, microtasks, type FakeHost } from "../__tests__/closePreflightHost";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setFetchImpl, setSocketFactory } from "../api/transport";
import { answerWindowQuestion, beginWindowClose, closeView, resetClosePreflightForTests, startClosePreflight } from "./closePreflight.svelte";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { applyPaneExec } from "./store.svelte";
import { acquireDocSession, releaseDocSession, resetDocSyncForTests, type DocSession } from "./docSync.svelte";
import {
  clearRecentlyClosedTabsForTest,
  closeTab,
  isClassicSaveRunning,
  reopenClosedTab,
  saveInFlightOrFailed,
  saveTab,
  type FileTab,
} from "./tabs.svelte";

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
  pushes(): Array<{ updates: unknown[] }> {
    return this.sent.map((s) => JSON.parse(s) as { type: string; updates: unknown[] }).filter((f) => f.type === "push");
  }
}

const WRITTEN = { mtime: 200, mtime_ns: "200000000000" };
const sockets: FakeSocket[] = [];
let host: FakeHost | null = null;
const cleanups: Array<() => void> = [];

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
  for (const cleanup of cleanups.splice(0)) cleanup();
  resetDocSyncForTests();
  setSocketFactory(null);
  setFetchImpl(null);
  vi.unstubAllGlobals();
  host?.remove();
  host = null;
  clearRecentlyClosedTabsForTest();
  resetLayout([]);
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

/// A document tab `id` in the layout with a bound editor and an attached
/// session on an open socket that records before it echoes.
async function attached(id: string): Promise<{ tab: FileTab; session: DocSession; socket: FakeSocket; view: EditorView }> {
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
  cleanups.push(() => {
    view.destroy();
    target.remove();
    releaseDocSession(tab.id);
  });
  await microtasks();
  const socket = sockets.at(-1)!;
  socket.open();
  socket.frame({ type: "hello", caps: ["durable-ack"] });
  socket.frame({ type: "snapshot", path: "notes/a.md", version: 0, doc: "hello", dirty: false, mtime_ns: "1000000000", size: 5, conflicted: false, cursors: [] });
  await microtasks();
  return { tab, session, socket, view };
}

function typeAtEnd(view: EditorView, text: string): void {
  const pos = view.state.doc.length;
  view.dispatch({ changes: { from: pos, insert: text }, selection: { anchor: pos + text.length } });
}

/// The session's push of the typed text echoed exactly, with `push-ok` and
/// the flush held back.
function echo(socket: FakeSocket): void {
  socket.frame({ type: "updates", version: 0, updates: socket.pushes()[0]!.updates });
}

async function started(): Promise<void> {
  host = fakeHost();
  startClosePreflight();
  await microtasks(40);
}

describe("a save that waits on the tab's live session", () => {
  test("does not hold a close of the tab once the session's exact echo came, with push-ok held past 2 s: nothing is asked and the tab closes", async () => {
    const { view, socket } = await attached("s1");
    await started();
    const write = vi.spyOn(api, "write").mockResolvedValue(WRITTEN);
    typeAtEnd(view, "A");
    await microtasks();
    const saving = saveTab(readTab("s1")!).catch(() => {});
    await microtasks();
    echo(socket);
    await microtasks();
    const closing = closeTab("pane-test", "s1");
    await vi.advanceTimersByTimeAsync(0);
    await microtasks(80);
    const atOnce = { asked: confirmState.open, open: readTab("s1") !== undefined };
    await vi.advanceTimersByTimeAsync(2_100);
    const late = { asked: confirmState.open, open: readTab("s1") !== undefined };
    if (confirmState.open) resolveConfirm(false);
    await closing;
    for (const cleanup of cleanups.splice(0)) cleanup();
    await vi.advanceTimersByTimeAsync(10_000);
    await saving;

    expect({ atOnce, late, writes: write.mock.calls.length }).toEqual({
      atOnce: { asked: false, open: false },
      late: { asked: false, open: false },
      writes: 0,
    });
  });

  test("does not read as a save that can still write the tab's text, while it holds off a new session", async () => {
    const { view, socket } = await attached("s2");
    typeAtEnd(view, "A");
    await microtasks();
    echo(socket);
    await microtasks();
    const saving = saveTab(readTab("s2")!).catch(() => {});
    await microtasks();
    const waiting = { writes: saveInFlightOrFailed(readTab("s2")!), holdsOffSession: isClassicSaveRunning("s2") };
    releaseDocSession("s2", { immediate: true });
    vi.spyOn(api, "write").mockResolvedValue(WRITTEN);
    await vi.advanceTimersByTimeAsync(10_000);
    await saving;

    expect(waiting).toEqual({ writes: false, holdsOffSession: true });
  });

  test("reads as a save that can still write once its session let go and its own request is out", async () => {
    const { view, socket } = await attached("s3");
    const write = deferred<typeof WRITTEN>();
    const writes = vi.spyOn(api, "write").mockImplementation(() => write.promise as never);
    typeAtEnd(view, "A");
    await microtasks();
    echo(socket);
    await microtasks();
    const saving = saveTab(readTab("s3")!).catch(() => {});
    await microtasks();
    releaseDocSession("s3", { immediate: true });
    await vi.advanceTimersByTimeAsync(10_000);
    await microtasks();
    const out = { sent: writes.mock.calls.length, writes: saveInFlightOrFailed(readTab("s3")!) };
    write.resolve(WRITTEN);
    await saving;

    expect({ out, after: saveInFlightOrFailed(readTab("s3")!) }).toEqual({ out: { sent: 1, writes: true }, after: false });
  });
});

describe("the window's question about a tab whose save waits on its live session", () => {
  const SAVE_RUNNING = "A save is still running and may still complete.";

  /// The window's close started on a desktop that asks, and its question
  /// once the drain's 2,000 ms passed.
  async function windowQuestion(): Promise<{ named: string[] | undefined; saveSentence: string | null | undefined }> {
    host!.answer("prepare_window_close", () => ({
      id: "dec-1",
      last_shown: false,
      other_sessions: 0,
      terminal_exit: false,
      close_redirects_to_host: false,
      hide_consequence: "departing",
    }));
    expect(beginWindowClose({ source: "red-dot" })).toBe("started");
    await vi.advanceTimersByTimeAsync(2_000);
    await microtasks(80);
    return { named: closeView.question?.atRisk.map((t) => t.tabId), saveSentence: closeView.question?.saveSentence };
  }

  test("names the tab for an edit typed after the save's exact echo, and does not say a save is still running", async () => {
    const { view, socket } = await attached("q1");
    await started();
    const write = vi.spyOn(api, "write").mockResolvedValue(WRITTEN);
    typeAtEnd(view, "A");
    await microtasks();
    const saving = saveTab(readTab("q1")!).catch(() => {});
    await microtasks();
    echo(socket);
    await microtasks();
    typeAtEnd(view, "B");
    await microtasks();
    const question = await windowQuestion();
    const withSession = { writes: saveInFlightOrFailed(readTab("q1")!), sent: write.mock.calls.length };
    answerWindowQuestion("keep-editing");
    for (const cleanup of cleanups.splice(0)) cleanup();
    await vi.advanceTimersByTimeAsync(10_000);
    await saving;

    expect({ question, withSession }).toEqual({
      question: { named: ["q1"], saveSentence: null },
      withSession: { writes: false, sent: 0 },
    });
  });

  test("says a save is still running once the session let go and the save's own request is out", async () => {
    const { view, socket } = await attached("q2");
    await started();
    // The save's own request is handed to fetch and held there: only its answer is out.
    vi.stubGlobal("crypto", { subtle: { digest: vi.fn(async () => new ArrayBuffer(32)) }, randomUUID: crypto.randomUUID.bind(crypto), getRandomValues: crypto.getRandomValues.bind(crypto) });
    const write = deferred<Response>();
    const fetch = vi.fn((_url: string, init?: RequestInit) => init?.method === "PUT" ? write.promise : Promise.resolve(new Response(JSON.stringify(WRITTEN), { status: 200 })));
    setFetchImpl(fetch);
    typeAtEnd(view, "A");
    await microtasks();
    echo(socket);
    await microtasks();
    const saving = saveTab(readTab("q2")!).catch(() => {});
    await microtasks();
    releaseDocSession("q2", { immediate: true });
    await vi.advanceTimersByTimeAsync(10_000);
    await microtasks();
    const sent = fetch.mock.calls.filter((c) => c[1]?.method === "PUT").length;
    const question = await windowQuestion();
    answerWindowQuestion("keep-editing");
    write.resolve(new Response(JSON.stringify(WRITTEN), { status: 200 }));
    await saving;

    expect({ sent, question }).toEqual({ sent: 1, question: { named: ["q2"], saveSentence: SAVE_RUNNING } });
  });
});

describe("a tab opened again while the write of its closed life is out", () => {
  test.each([
    ["is taken", (write: ReturnType<typeof deferred<typeof WRITTEN>>) => write.resolve(WRITTEN)],
    ["is refused", (write: ReturnType<typeof deferred<typeof WRITTEN>>) => write.reject(new Error("disk full"))],
  ])("takes no live session until that write %s, and takes one then", async (_how, answer) => {
    resetLayout([fileTab({ id: "r1", path: "notes/a.md", content: "typed", saved: "hello", savedMtimeNs: "1000000000", mode: "source" })]);
    const write = deferred<typeof WRITTEN>();
    const writes = vi.spyOn(api, "write").mockImplementation(() => write.promise as never);
    const saving = saveTab(readTab("r1")!).catch(() => {});
    await microtasks();
    const sent = writes.mock.calls.length;
    const closed = readTab("r1")!.tabLifetimeId;
    await closeTab("pane-test", "r1", { force: true });
    const reopened = reopenClosedTab() && readTab("r1")!.tabLifetimeId !== closed;
    const early = acquireDocSession(readTab("r1")!);
    const heldOff = isClassicSaveRunning("r1");
    answer(write);
    await saving;
    await microtasks();
    const free = isClassicSaveRunning("r1");
    const late = acquireDocSession(readTab("r1")!);
    cleanups.push(() => releaseDocSession("r1"));

    expect({ sent, reopened, early: early === null, heldOff, free, late: late !== null }).toEqual({
      sent: 1,
      reopened: true,
      early: true,
      heldOff: true,
      free: false,
      late: true,
    });
  });

  test("a tab on another path takes its session while that write is out", async () => {
    resetLayout([
      fileTab({ id: "r2", path: "notes/a.md", content: "typed", saved: "hello", savedMtimeNs: "1000000000", mode: "source" }),
      fileTab({ id: "r3", path: "notes/b.md", content: "hello", saved: "hello", savedMtimeNs: "1000000000", mode: "source" }),
    ]);
    const write = deferred<typeof WRITTEN>();
    vi.spyOn(api, "write").mockImplementation(() => write.promise as never);
    const saving = saveTab(readTab("r2")!).catch(() => {});
    await microtasks();
    const other = acquireDocSession(readTab("r3")!);
    cleanups.push(() => releaseDocSession("r3"));
    const seen = { heldOff: isClassicSaveRunning("r3"), session: other !== null };
    write.resolve(WRITTEN);
    await saving;

    expect(seen).toEqual({ heldOff: false, session: true });
  });
});

describe("a scripted close's wait on a live session", () => {
  test("ends 2,000 ms after the page took the command, not after the close began", async () => {
    const { view } = await attached("w1");
    await started();
    typeAtEnd(view, "A");
    await microtasks();
    let answered = false;
    void applyPaneExec({ kind: "close_tab", pane_id: "pane-test", tab_id: "w1" } as never, undefined, Date.now() - 1_500).then(() => (answered = true));
    await vi.advanceTimersByTimeAsync(499);
    await microtasks(80);
    const early = answered;
    await vi.advanceTimersByTimeAsync(1);
    await microtasks(80);

    expect({ early, answered, open: readTab("w1") !== undefined }).toEqual({ early: false, answered: true, open: true });
  });
});
