// @vitest-environment jsdom
//
// The budget of a tab's or a pane's close for its drain: 2000 ms from when the page took the request for the close, which a close asked for from outside the page (a pane close from the command line) names as the time its request arrived, so the wait it already spent on the way counts.
//
// A live-synced tab with an edit its pump has not had confirmed gives the drain something to wait on; fake timers run the budget.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { microtasks } from "../__tests__/closePreflightHost";
import { blank, goLive, installDocSockets, load, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { setSocketFactory } from "../api/transport";
import { beginLocalClose, drainLocalClose, finishLocalClose, resetClosePreflightForTests, type LocalClose } from "./closePreflight.svelte";
import { pumpFor, resetTabDocsForTests } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, setTabContentByPerson } from "./tabs.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

beforeEach(() => {
  vi.useFakeTimers();
  installDocSockets();
});

afterEach(async () => {
  resetClosePreflightForTests();
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

/// A pumped tab whose live socket carries one edit of this window the server has not confirmed: the tab's lifetime.
async function unconfirmed(): Promise<string> {
  resetLayout([blank("t1")]);
  await load("t1", "hello");
  expect(pumpFor("t1") !== undefined, "the load bound a pump").toBe(true);
  goLive();
  expect(setTabContentByPerson(readTab("t1")!, "helloA")).toBe("applied");
  await turns();
  expect(pumpFor("t1")!.settledNow()).toBe(false);
  return readTab("t1")!.tabLifetimeId;
}

/// Starts the drain of `close` and says, at any later moment, whether it has ended.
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
