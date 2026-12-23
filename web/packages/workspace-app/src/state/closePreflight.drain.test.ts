// @vitest-environment jsdom
//
// The close controller's drain over a live-synced tab: it waits on the tab's pump only while an edit of this window is still unconfirmed and a transport can still answer, within the request's `drainMs` from receipt (or 2000 ms from the person's gesture), ends at the edit's echo, takes no timer when nothing is pending, and releases its wait when a newer request takes over. A tab's close of a live-synced tab is drained the same way and starts no save of its own: it ends at the echo with nothing asked, asks at once when the transport is down, and no write of the tab's text follows its removal.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { fakeHost, microtasks, type FakeHost } from "../__tests__/closePreflightHost";
import { echo, hello, resume } from "../__tests__/replicaPump";
import { blank, docSockets, installDocSockets, L1, lastDocSocket, load, turns, type DocSocket } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import { answerWindowQuestion, beginWindowClose, closeDocumentId, closeView, resetClosePreflightForTests, startClosePreflight } from "./closePreflight.svelte";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { pumpFor, resetTabDocsForTests } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, closeTab, isClassicSaveRunning, saveTab, setTabContentByPerson } from "./tabs.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

let host: FakeHost | null = null;

beforeEach(() => {
  vi.useFakeTimers();
  installDocSockets();
});

afterEach(async () => {
  if (confirmState.open) resolveConfirm(false);
  resetClosePreflightForTests();
  resetTabDocsForTests();
  setSocketFactory(null);
  host?.remove();
  host = null;
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

/// A pumped tab `id` of "hello" in the layout, its one socket live.
async function attached(id = "t1"): Promise<DocSocket> {
  resetLayout([blank(id)]);
  await load(id, "hello");
  expect(pumpFor(id) !== undefined, "the load bound a pump").toBe(true);
  const socket = lastDocSocket();
  socket.deliver(hello(), resume(1, L1));
  await turns();
  return socket;
}

/// The person types "A" at the end of the tab's text: its push goes out and is not answered.
async function typeA(id = "t1"): Promise<void> {
  expect(setTabContentByPerson(readTab(id)!, "helloA")).toBe("applied");
  await turns();
  expect(pumpFor(id)!.settledNow()).toBe(false);
}

/// The server's log of the socket's push, with `push-ok` and the flush held back.
function echoOnly(socket: DocSocket): void {
  socket.deliver(echo(socket.lastPush()));
}

/// Drops the socket as the network does.
function drop(socket: DocSocket): void {
  socket.readyState = 3;
  socket.onclose?.({ code: 1006 });
}

async function started(): Promise<string> {
  host = fakeHost();
  startClosePreflight();
  await microtasks(40);
  return closeDocumentId()!;
}

function request(documentId: string, requestId: string, drainMs = 2000): void {
  host!.request({ requestId, documentId, action: "quit", mode: "report_only", drainMs, activeTransfer: "none" });
}

describe("the drain over a pumped tab", () => {
  test.each([2000, 700])("waits on an unconfirmed edit until the request's drainMs of %i ms from receipt, then reports", async (drainMs) => {
    await attached();
    const doc = await started();
    await typeA();
    request(doc, "r1", drainMs);
    await vi.advanceTimersByTimeAsync(drainMs - 1);
    const before = host!.reports().length;
    await vi.advanceTimersByTimeAsync(1);
    await microtasks();

    expect({ before, after: host!.reports().length }).toEqual({ before: 0, after: 1 });
  });

  test("ends at the edit's echo, before push-ok and before the budget", async () => {
    const socket = await attached();
    const doc = await started();
    await typeA();
    request(doc, "r1");
    await vi.advanceTimersByTimeAsync(300);
    const waiting = host!.reports().length;
    echoOnly(socket);
    await microtasks();

    expect({ waiting, reports: host!.reports().length }).toEqual({ waiting: 0, reports: 1 });
  });

  test("takes no timer when nothing is pending", async () => {
    await attached();
    const doc = await started();
    const timers = vi.getTimerCount();
    request(doc, "r1");
    const during = vi.getTimerCount();
    await microtasks();

    expect({ added: during - timers, reports: host!.reports().length }).toEqual({ added: 0, reports: 1 });
  });

  test("does not wait on a transport that is already down", async () => {
    const socket = await attached();
    const doc = await started();
    await typeA();
    drop(socket);
    request(doc, "r1");
    await microtasks();

    expect(host!.reports().length).toBe(1);
  });

  test("a newer request releases the older one's wait: its timer goes and it never reports", async () => {
    await attached();
    const doc = await started();
    await typeA();
    const timers = vi.getTimerCount();
    request(doc, "r-old");
    const waiting = vi.getTimerCount() - timers;
    request(doc, "r-new", 0);
    const released = vi.getTimerCount() - timers;
    await microtasks();
    await vi.advanceTimersByTimeAsync(2_500);

    expect({ waiting, released, reported: host!.reports().map((r) => r.requestId) }).toEqual({
      waiting: 1,
      released: 0,
      reported: ["r-new"],
    });
  });

  test("a window close waits 2000 ms from the gesture before it prepares", async () => {
    await attached();
    await started();
    host!.answer("prepare_window_close", () => null);
    await typeA();
    expect(beginWindowClose({ source: "red-dot" })).toBe("started");
    await vi.advanceTimersByTimeAsync(1_999);
    const before = host!.sent("prepare_window_close").length;
    await vi.advanceTimersByTimeAsync(1);
    await microtasks();

    expect({ before, after: host!.sent("prepare_window_close").length }).toEqual({ before: 0, after: 1 });
  });

  test("the window's question names the tab for an edit the server has not confirmed, its Save's exchange still out, and does not say a save is still running", async () => {
    await attached("q1");
    await started();
    const write = vi.spyOn(api, "write");
    const sync = vi.spyOn(api, "docSync").mockReturnValue(new Promise(() => {}));
    await typeA("q1");
    void saveTab(readTab("q1")!).catch(() => {});
    await turns();
    const out = sync.mock.calls.length;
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
    const question = { named: closeView.question?.atRisk.map((t) => t.tabId), saveSentence: closeView.question?.saveSentence };
    answerWindowQuestion("keep-editing");

    expect({ out, question, writes: write.mock.calls.length }).toEqual({ out: 1, question: { named: ["q1"], saveSentence: null }, writes: 0 });
  });
});

describe("a tab's close over a pumped tab", () => {
  // Each test names its own tab, so nothing one leaves running is another's.

  test("ends at the edit's echo with push-ok held past 2 s: nothing is asked, no save runs and the tab closes", async () => {
    const socket = await attached("c1");
    await started();
    const write = vi.spyOn(api, "write");
    const sync = vi.spyOn(api, "docSync");
    await typeA("c1");
    const closing = closeTab("pane-test", "c1");
    await vi.advanceTimersByTimeAsync(100);
    const saving = isClassicSaveRunning("c1");
    const waiting = readTab("c1") !== undefined;
    echoOnly(socket);
    await vi.advanceTimersByTimeAsync(0);
    await microtasks(80);
    const atEcho = { asked: confirmState.open, open: readTab("c1") !== undefined };
    await vi.advanceTimersByTimeAsync(2_100);
    const late = { asked: confirmState.open, open: readTab("c1") !== undefined };
    if (confirmState.open) resolveConfirm(false);
    await closing;

    expect({ saving, waiting, atEcho, late, writes: write.mock.calls.length, syncs: sync.mock.calls.length }).toEqual({
      saving: false,
      waiting: true,
      atEcho: { asked: false, open: false },
      late: { asked: false, open: false },
      writes: 0,
      syncs: 0,
    });
  });

  test("asks at once when the transport is down, and does not say a save is running", async () => {
    const socket = await attached("c2");
    await started();
    await typeA("c2");
    drop(socket);
    const closing = closeTab("pane-test", "c2");
    await microtasks(80);
    const atOnce = { asked: confirmState.open, message: confirmState.open ? confirmState.message : null, saving: isClassicSaveRunning("c2") };
    if (confirmState.open) resolveConfirm(false);
    await vi.advanceTimersByTimeAsync(2_100);
    if (confirmState.open) resolveConfirm(false);
    await closing;

    expect(atOnce).toEqual({
      asked: true,
      message: "a.md holds edits that are not confirmed saved. They will be lost.",
      saving: false,
    });
  });

  test("leaves no write behind once the tab is gone", async () => {
    const socket = await attached("c3");
    await started();
    const write = vi.spyOn(api, "write");
    const sync = vi.spyOn(api, "docSync");
    await typeA("c3");
    const closing = closeTab("pane-test", "c3");
    await vi.advanceTimersByTimeAsync(100);
    echoOnly(socket);
    await vi.advanceTimersByTimeAsync(2_100);
    // Close without saving, where the close asked.
    if (confirmState.open) resolveConfirm(true);
    await closing;
    const removed = readTab("c3") === undefined;
    const dialed = docSockets.length;
    await vi.advanceTimersByTimeAsync(10_000);
    await microtasks(80);

    expect({ removed, writes: write.mock.calls.length, syncs: sync.mock.calls.length, redialed: docSockets.length - dialed }).toEqual({
      removed: true, writes: 0, syncs: 0, redialed: 0,
    });
  });

  test("a Save whose exchange is out writes nothing once its tab has closed", async () => {
    const socket = await attached("c4");
    const write = vi.spyOn(api, "write");
    const sync = vi.spyOn(api, "docSync").mockReturnValue(new Promise(() => {}));
    await typeA("c4");
    socket.deliver(echo(socket.lastPush()));
    await turns();
    const saving = saveTab(readTab("c4")!).catch(() => {});
    await turns();
    const out = sync.mock.calls.length;
    await closeTab("pane-test", "c4", { force: true });
    const dialed = docSockets.length;
    await vi.advanceTimersByTimeAsync(10_000);
    await saving;

    expect({ out, removed: readTab("c4") === undefined, writes: write.mock.calls.length, syncs: sync.mock.calls.length, redialed: docSockets.length - dialed }).toEqual({
      out: 1,
      removed: true,
      writes: 0,
      syncs: 1,
      redialed: 0,
    });
  });
});
