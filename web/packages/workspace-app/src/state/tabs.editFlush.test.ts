// @vitest-environment jsdom
//
// A mounted editor registers two ways to take the input it has not read
// into its tab: `send`, which also sends what a live session or a board
// would send for it, and `hold`, which sends nothing and says whether input
// stayed unread. A close, a move, a remote layout and a read of the buffers
// run `send` and never `hold`; the flush before the window goes runs `hold`
// and never `send`. A hold that throws reads as input left unread.

import { afterEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import { fileTab, resetLayout } from "../__tests__/tabs";
import {
  clearRecentlyClosedTabsForTest,
  closeFileTabAfterMove,
  closeTab,
  closeTabsInPane,
  editFlushTabIds,
  flushEditsToRecovery,
  flushTabEdits,
  holdTabEdits,
  reconcileLayout,
  registerPendingEditFlush,
  sendTabEdits,
} from "./tabs.svelte";
import * as editorBuffer from "./editorBuffer";

const forgets: Array<() => void> = [];

afterEach(() => {
  for (const forget of forgets.splice(0)) forget();
  vi.restoreAllMocks();
  resetLayout([]);
  clearRecentlyClosedTabsForTest();
});

/// A flush registered for `tabId` whose send and hold record their calls;
/// the hold answers `unread`.
function register(tabId: string, unread = false) {
  const flush = { send: vi.fn(), hold: vi.fn(() => unread) };
  forgets.push(registerPendingEditFlush(tabId, flush));
  return flush;
}

describe("holdTabEdits", () => {
  test("reads false for a tab with no registered flush", () => {
    expect(holdTabEdits("no-editor")).toBe(false);
  });

  test("answers what the hold answers, and runs no send", () => {
    const read = register("read", false);
    const unread = register("unread", true);

    expect({ read: holdTabEdits("read"), unread: holdTabEdits("unread"), sends: read.send.mock.calls.length + unread.send.mock.calls.length })
      .toEqual({ read: false, unread: true, sends: 0 });
  });

  test("reads true when the hold throws, and logs it", () => {
    const logged = vi.spyOn(console, "error").mockImplementation(() => {});
    forgets.push(registerPendingEditFlush("broken", { send: vi.fn(), hold: () => { throw new Error("hold failed"); } }));

    expect({ held: holdTabEdits("broken"), logged: logged.mock.calls.length }).toEqual({ held: true, logged: 1 });
  });
});

describe("sendTabEdits", () => {
  test("runs the send and no hold, and lets a throw reach the caller", () => {
    const flush = register("sent");
    sendTabEdits("sent");
    forgets.push(registerPendingEditFlush("throws", { send: () => { throw new Error("send failed"); }, hold: () => false }));

    expect(() => sendTabEdits("throws")).toThrow("send failed");
    expect({ sends: flush.send.mock.calls.length, holds: flush.hold.mock.calls.length }).toEqual({ sends: 1, holds: 0 });
  });

  test("does nothing for a tab with no registered flush", () => {
    expect(() => sendTabEdits("no-editor")).not.toThrow();
  });
});

describe("editFlushTabIds", () => {
  test("lists each tab with a registered flush, and a stale unregister leaves the flush that replaced it", () => {
    const forgetFirst = registerPendingEditFlush("a", { send() {}, hold: () => false });
    register("b");
    register("a");
    forgetFirst();

    expect(editFlushTabIds().sort()).toEqual(["a", "b"]);
  });
});

describe("the callers that send never hold", () => {
  test("flushTabEdits", () => {
    const tab = fileTab({ id: "t" });
    resetLayout([tab]);
    const flush = register("t");
    flushTabEdits([tab]);

    expect({ sends: flush.send.mock.calls.length, holds: flush.hold.mock.calls.length }).toEqual({ sends: 1, holds: 0 });
  });

  test("a tab's close, and the close confirmation it runs", async () => {
    const tab = fileTab({ id: "t" });
    const pane = resetLayout([tab]);
    const flush = register("t");
    await closeTab(pane.id, "t");

    expect({ closed: pane.tabs.length, sent: flush.send.mock.calls.length >= 1, holds: flush.hold.mock.calls.length }).toEqual({
      closed: 0, sent: true, holds: 0,
    });
  });

  test("a pane's close confirmation", async () => {
    const pane = resetLayout([fileTab({ id: "t" }), fileTab({ id: "u", path: "notes/b.md" })]);
    const t = register("t");
    const u = register("u");
    await closeTabsInPane(pane.id);

    expect({ closed: pane.tabs.length, sends: [t.send.mock.calls.length, u.send.mock.calls.length], holds: t.hold.mock.calls.length + u.hold.mock.calls.length })
      .toEqual({ closed: 0, sends: [1, 1], holds: 0 });
  });

  test("the close of a tab moved to another window", async () => {
    const pane = resetLayout([fileTab({ id: "t" })]);
    const flush = register("t");
    await closeFileTabAfterMove(pane.id, "t");

    expect({ closed: pane.tabs.length, sends: flush.send.mock.calls.length, holds: flush.hold.mock.calls.length }).toEqual({
      closed: 0, sends: 1, holds: 0,
    });
  });

  test("a remote layout that drops the tab", () => {
    const pane = resetLayout([fileTab({ id: "t" })]);
    const flush = register("t");
    reconcileLayout({ k: "l", t: [] });

    expect({ closed: pane.tabs.length, sends: flush.send.mock.calls.length, holds: flush.hold.mock.calls.length }).toEqual({
      closed: 0, sends: 1, holds: 0,
    });
  });
});

describe("flushEditsToRecovery", () => {
  test("holds every tab's input, sends none, and still writes the recovery buffers when a hold throws", () => {
    const logged = vi.spyOn(console, "error").mockImplementation(() => {});
    const writes = vi.spyOn(editorBuffer, "flushPendingBufferWrites");
    const before = register("before", false);
    forgets.push(registerPendingEditFlush("broken", { send: vi.fn(), hold: () => { throw new Error("hold failed"); } }));
    const after = register("after", true);
    flushEditsToRecovery();

    expect({
      holds: [before.hold.mock.calls.length, after.hold.mock.calls.length],
      sends: before.send.mock.calls.length + after.send.mock.calls.length,
      logged: logged.mock.calls.length,
      written: writes.mock.calls.length,
    }).toEqual({ holds: [1, 1], sends: 0, logged: 1, written: 1 });
  });
});
