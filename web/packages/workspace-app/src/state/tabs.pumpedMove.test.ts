// @vitest-environment jsdom
//
// The close of a pumped tab that moved to another window, at its two steps
// around the wait: it kicks the pump, so an edit the pump holds goes out
// within the wait even where nothing else drives the pump, and once the wait
// ends it reads the tab again and keeps it where a load replaced the one it
// waited on, whatever the new load holds.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { blank, goLive, installDocSockets, land, lastDocSocket, load, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { setSocketFactory } from "../api/transport";
import { resetClosePreflightForTests } from "./closePreflight.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { pumpFor, replicaReading, resetTabDocsForTests } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, closeFileTabAfterMove, setTabContentByPerson } from "./tabs.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";
const STAYS = "a.md was not saved and stays in this window.";

let notes: string[] = [];

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  notes = [];
  setNotifyHandler((msg) => notes.push(msg));
  installDocSockets();
});

afterEach(async () => {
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

async function pumped(): Promise<void> {
  resetLayout([blank(TAB)]);
  await load(TAB, "hello\n");
  goLive();
}

/// Runs `p` to its end, moving the clock 100 ms at a time; whether it ended.
async function settleWithin(p: Promise<unknown>, limitMs = 5_000): Promise<boolean> {
  let done = false;
  void p.then(() => (done = true));
  await turns();
  for (let spent = 0; !done && spent < limitMs; spent += 100) await vi.advanceTimersByTimeAsync(100);
  return done;
}

describe("a pumped tab moved to another window", () => {
  // The pump hears of the edit from the hub alone, and here the edit's own kick is lost: only the move's kick can send it within the wait.
  test("kicks its pump, which sends the edit it holds, and closes once that lands", async () => {
    await pumped();
    const pump = pumpFor(TAB)!;
    const kick = pump.kick.bind(pump);
    let moving = false;
    vi.spyOn(pump, "kick").mockImplementation(() => {
      if (moving) kick();
    });
    expect(setTabContentByPerson(readTab(TAB)!, "hello!\n")).toBe("applied");
    await turns();
    const before = lastDocSocket().pushes().length;

    moving = true;
    const closing = closeFileTabAfterMove("pane-test", TAB);
    await turns();
    const sent = lastDocSocket().pushes().length;
    if (sent > 0) land();
    const ended = await settleWithin(closing);

    expect({ before, sent, ended, open: readTab(TAB) !== undefined }).toEqual({ before: 0, sent: 1, ended: true, open: false });
  });

  test("stays where a load installed while it waited, though the new load holds nothing at risk", async () => {
    await pumped();
    const pump = pumpFor(TAB)!;
    let release = (): void => {};
    vi.spyOn(pump, "whenSettled").mockImplementation(() => new Promise((resolve) => (release = () => resolve("settled"))));

    const closing = closeFileTabAfterMove("pane-test", TAB);
    await turns();
    await load(TAB, "disk text\n");
    goLive();
    await turns();
    const reloaded = { newPump: pumpFor(TAB) !== pump, status: replicaReading(TAB)?.status };
    release();
    await settleWithin(closing);

    expect({ reloaded, open: readTab(TAB) !== undefined, note: notes.at(-1) })
      .toEqual({ reloaded: { newPump: true, status: "saved" }, open: true, note: STAYS });
  });
});
