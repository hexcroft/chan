// @vitest-environment jsdom
//
// A pumped tab's close. A move to another window closes it only once its pump has settled within the local drain's deadline, with no disk flush and no write over the files route, and keeps it here for anything still at risk. A close's drain waits on the pump, and the close's reading names what the pump has not settled, from the pump alone.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { flushFrame, hello, pushFailed, resume } from "../__tests__/replicaPump";
import { blank, goLive, installDocSockets, L1, land, lastDocSocket, load, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import { beginLocalClose, drainLocalClose, finishLocalClose, resetClosePreflightForTests } from "./closePreflight.svelte";
import { riskReasons } from "./closeState.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { needsCopy } from "./recoveryCopies.svelte";
import { applyPaneExec } from "./store.svelte";
import { pumpFor, resetTabDocsForTests } from "./tabDocs.svelte";
import {
  clearRecentlyClosedTabsForTest,
  closeFileTabAfterMove,
  registerPendingEditFlush,
  saveTab,
  setTabContentByPerson,
} from "./tabs.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";
const STAYS = "a.md was not saved and stays in this window.";

let notes: string[] = [];
const cleanups: Array<() => void> = [];

beforeEach(() => {
  vi.useFakeTimers();
  notes = [];
  setNotifyHandler((msg) => notes.push(msg));
  installDocSockets();
});

afterEach(async () => {
  for (const cleanup of cleanups.splice(0)) cleanup();
  resetClosePreflightForTests();
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  setNotifyHandler(() => {});
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

/// A pumped tab of "hello\n" whose socket is live, with `edited` typed if given: its push is out and unanswered.
async function pumped(edited?: string): Promise<void> {
  resetLayout([blank(TAB)]);
  await load(TAB, "hello\n");
  goLive();
  if (edited !== undefined) {
    expect(setTabContentByPerson(readTab(TAB)!, edited)).toBe("applied");
    await turns();
  }
}

/// Runs `p` to its end, moving the clock 100 ms at a time; the clock it took.
async function settleWithin<T>(p: Promise<T>, limitMs = 5_000): Promise<number> {
  let done = false;
  void p.then(() => (done = true));
  let spent = 0;
  await turns();
  while (!done && spent < limitMs) {
    await vi.advanceTimersByTimeAsync(100);
    spent += 100;
  }
  return spent;
}

describe("a pumped tab moved to another window", () => {
  test("closes once its edits are confirmed, with no flush and no write", async () => {
    await pumped("hello!\n");
    const write = vi.spyOn(api, "write");
    const sync = vi.spyOn(api, "docSync");

    const moving = closeFileTabAfterMove("pane-test", TAB);
    await vi.advanceTimersByTimeAsync(300);
    const waiting = readTab(TAB) !== undefined;
    land();
    const spent = await settleWithin(moving);

    expect({ waiting, open: readTab(TAB) !== undefined, writes: write.mock.calls.length, syncs: sync.mock.calls.length, early: spent < 1_000 })
      .toEqual({ waiting: true, open: false, writes: 0, syncs: 0, early: true });
  });

  test("stays, saying so, when the drain's deadline passes with its edits unconfirmed", async () => {
    await pumped("hello!\n");

    const spent = await settleWithin(closeFileTabAfterMove("pane-test", TAB));

    expect({ open: readTab(TAB)?.content, note: notes.at(-1), bounded: spent >= 1_900 && spent <= 2_100 })
      .toEqual({ open: "hello!\n", note: STAYS, bounded: true });
  });

  test("stays when its editor holds input it could not read, its edits all confirmed", async () => {
    await pumped();
    cleanups.push(registerPendingEditFlush(TAB, { send() {}, hold: () => true, pending: () => true }));

    await settleWithin(closeFileTabAfterMove("pane-test", TAB));

    expect({ open: readTab(TAB) !== undefined, note: notes.at(-1) }).toEqual({ open: true, note: STAYS });
  });

  // Input that reaches the editor while the pump settles is read by the hold at the end of the wait, which the one before it did not see.
  test("stays when its editor holds input at the end of the wait that it did not hold at the start, its edits all confirmed", async () => {
    await pumped();
    let holds = 0;
    cleanups.push(registerPendingEditFlush(TAB, { send() {}, hold: () => ++holds > 1, pending: () => false }));

    await settleWithin(closeFileTabAfterMove("pane-test", TAB));

    expect({ open: readTab(TAB) !== undefined, note: notes.at(-1) }).toEqual({ open: true, note: STAYS });
  });

  test("stays after a push the server could not record", async () => {
    await pumped("hello!\n");
    lastDocSocket().deliver(pushFailed(1, "quota"));

    await settleWithin(closeFileTabAfterMove("pane-test", TAB));

    expect({ open: readTab(TAB) !== undefined, note: notes.at(-1) }).toEqual({ open: true, note: STAYS });
  });

  test("closes at once when nothing is out", async () => {
    await pumped();
    const sync = vi.spyOn(api, "docSync");

    const spent = await settleWithin(closeFileTabAfterMove("pane-test", TAB));

    expect({ open: readTab(TAB) !== undefined, syncs: sync.mock.calls.length, prompt: spent < 500 }).toEqual({ open: false, syncs: 0, prompt: true });
  });
});

describe("a close's drain", () => {
  test("waits on a pumped tab's pump until its edits are confirmed", async () => {
    await pumped("hello!\n");
    const close = beginLocalClose([readTab(TAB)!.tabLifetimeId], ["pane-test"], Date.now())!;
    let ended = false;
    void drainLocalClose(close).then(() => (ended = true));

    await vi.advanceTimersByTimeAsync(300);
    const waiting = !ended;
    land();
    await turns();
    await vi.advanceTimersByTimeAsync(0);

    expect({ waiting, ended }).toEqual({ waiting: true, ended: true });
    finishLocalClose(close, "restored");
  });

  // The pump of a tab with no editor mounted hears of its edits from the hub alone. Here the edit's own kick is lost, so only the drain's kick can send it within the drain.
  test("kicks the pump of a target with no editor mounted, which sends the edit it holds", async () => {
    await pumped();
    const pump = pumpFor(TAB)!;
    const kick = pump.kick.bind(pump);
    let draining = false;
    vi.spyOn(pump, "kick").mockImplementation(() => {
      if (draining) kick();
    });
    expect(setTabContentByPerson(readTab(TAB)!, "hello!\n")).toBe("applied");
    await turns();
    const before = lastDocSocket().pushes().length;
    const close = beginLocalClose([readTab(TAB)!.tabLifetimeId], ["pane-test"], Date.now())!;

    draining = true;
    let ended = false;
    void drainLocalClose(close).then(() => (ended = true));
    const sent = lastDocSocket().pushes().length;

    expect({ before, sent }).toEqual({ before: 0, sent: 1 });
    land();
    await turns();
    await vi.advanceTimersByTimeAsync(0);
    expect(ended).toBe(true);
    finishLocalClose(close, "restored");
  });
});

describe("a scripted close's wait on a pumped tab's pump", () => {
  test("ends 2,000 ms after the page took the command, not after the close began, and the tab stays", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    expect(pumpFor(TAB) !== undefined, "the load bound a pump").toBe(true);
    goLive();
    expect(setTabContentByPerson(readTab(TAB)!, "hello!\n")).toBe("applied");
    await turns();
    let answered = false;
    void applyPaneExec({ kind: "close_tab", pane_id: "pane-test", tab_id: TAB } as never, undefined, Date.now() - 1_500).then(() => (answered = true));
    await vi.advanceTimersByTimeAsync(499);
    await turns(80);
    const early = answered;
    await vi.advanceTimersByTimeAsync(1);
    await turns(80);

    expect({ early, answered, open: readTab(TAB) !== undefined }).toEqual({ early: false, answered: true, open: true });
  });
});

describe("the close's reading of a pumped tab", () => {
  test("is empty for a fresh load whatever the tab's own marks say, and names each unsettled term until it settles", async () => {
    await pumped();
    const tab = () => readTab(TAB)!;
    tab().unresolvedLiveSave = true;
    tab().unresolvedLivePush = true;
    const fresh = { reasons: riskReasons(tab()), copy: needsCopy(tab()) };
    tab().unresolvedLiveSave = false;
    tab().unresolvedLivePush = false;

    setTabContentByPerson(tab(), "hello!\n");
    await turns();
    const queued = { reasons: riskReasons(tab()), copy: needsCopy(tab()) };
    lastDocSocket().deliver(pushFailed(1, "quota"));
    const failed = riskReasons(tab());
    await vi.advanceTimersByTimeAsync(300);
    land();
    await turns();
    const landed = { reasons: riskReasons(tab()), copy: needsCopy(tab()) };

    expect({ fresh, queued, failed, landed }).toEqual({
      fresh: { reasons: [], copy: false },
      queued: { reasons: ["replica-queued"], copy: true },
      failed: ["replica-queued", "replica-record-failure"],
      landed: { reasons: [], copy: false },
    });
  });

  test("names a disk write the server failed until a clean flush", async () => {
    await pumped();
    vi.spyOn(api, "docSync").mockResolvedValue({ status: 200, body: { frames: [hello(), resume(1, L1), flushFrame(true, "EIO")] } });
    await saveTab(readTab(TAB)!);

    expect(riskReasons(readTab(TAB)!)).toEqual(["replica-flush-error"]);
  });
});
