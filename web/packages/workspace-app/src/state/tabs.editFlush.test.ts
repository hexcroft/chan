// @vitest-environment jsdom
//
// A mounted editor registers two ways to take the input it has not read
// into its tab: `send`, which also sends what a live session or a board
// would send for it, and `hold`, which sends nothing and says whether input
// stayed unread. A close, a move and a remote layout run `send` and never
// `hold`; the flush before the page may go runs `hold` and never `send`, and
// stores every recovery copy; a deliberate leave runs that flush and then
// each tab's `send`. A hold that throws reads as input left unread.

import { flushSync } from "svelte";
import { afterEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import { fileTab, resetLayout } from "../__tests__/tabs";
import {
  clearRecentlyClosedTabsForTest,
  closeFileTabAfterMove,
  closeTab,
  closeTabsInPane,
  editFlushTabIds,
  flushEditsBeforeLeave,
  flushEditsToRecovery,
  flushTabEdits,
  holdTabEdits,
  reconcileLayout,
  registerPendingEditFlush,
  sendTabEdits,
} from "./tabs.svelte";
import { installRecovery, recoveryKeys, storedCopyText } from "../__tests__/recoveryStorage";
import { workspace } from "./workspace.svelte";
import type { WorkspaceInfo } from "../api/types";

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

describe("a tab's or a pane's close reads each editor's input before it sends it", () => {
  /// The order the flush's hold and send ran in.
  function order(flush: ReturnType<typeof register>): string[] {
    const calls = [
      ...flush.hold.mock.invocationCallOrder.map((n) => [n, "hold"] as const),
      ...flush.send.mock.invocationCallOrder.map((n) => [n, "send"] as const),
    ];
    return calls.sort((a, b) => a[0] - b[0]).map(([, what]) => what);
  }

  test("a tab's close", async () => {
    const tab = fileTab({ id: "t" });
    const pane = resetLayout([tab]);
    const flush = register("t");
    await closeTab(pane.id, "t");

    expect({ closed: pane.tabs.length, first: order(flush).slice(0, 2) }).toEqual({ closed: 0, first: ["hold", "send"] });
  });

  test("a pane's close", async () => {
    const pane = resetLayout([fileTab({ id: "t" }), fileTab({ id: "u", path: "notes/b.md" })]);
    const t = register("t");
    const u = register("u");
    await closeTabsInPane(pane.id);

    expect({ closed: pane.tabs.length, t: order(t).slice(0, 2), u: order(u).slice(0, 2), sends: [t.send.mock.calls.length, u.send.mock.calls.length] })
      .toEqual({ closed: 0, t: ["hold", "send"], u: ["hold", "send"], sends: [1, 1] });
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

/// A tab whose text is not its saved text, so it needs a recovery copy, in
/// a workspace window whose root has arrived, with the recovery copies
/// installed as the app installs them.
function unsavedTab(): void {
  workspace.info = { root: "/ws" } as unknown as WorkspaceInfo;
  forgets.push(installRecovery(), () => {
    workspace.info = null;
    for (const key of recoveryKeys()) localStorage.removeItem(key);
  });
  resetLayout([fileTab({ id: "unsaved", content: "typed, not saved" })]);
  flushSync();
}

describe("flushEditsToRecovery", () => {
  test("holds every tab's input, sends none, and still stores the recovery copies when a hold throws", () => {
    unsavedTab();
    const logged = vi.spyOn(console, "error").mockImplementation(() => {});
    const before = register("before", false);
    forgets.push(registerPendingEditFlush("broken", { send: vi.fn(), hold: () => { throw new Error("hold failed"); } }));
    const after = register("after", true);
    flushEditsToRecovery();

    expect({
      holds: [before.hold.mock.calls.length, after.hold.mock.calls.length],
      sends: before.send.mock.calls.length + after.send.mock.calls.length,
      logged: logged.mock.calls.length,
      stored: storedCopyText("notes/a.md"),
    }).toEqual({ holds: [1, 1], sends: 0, logged: 1, stored: "typed, not saved" });
  });
});

describe("flushEditsBeforeLeave", () => {
  test("holds every tab, stores the recovery copies, then sends each tab's edits, a send that throws caught", () => {
    unsavedTab();
    const order: string[] = [];
    const setItem = Storage.prototype.setItem;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
      if (key.startsWith("chan:recovery:")) order.push("store");
      return setItem.call(this, key, value);
    });
    const logged = vi.spyOn(console, "error").mockImplementation(() => {});
    for (const id of ["a", "b"]) {
      forgets.push(registerPendingEditFlush(id, {
        send: () => {
          order.push(`send ${id}`);
          if (id === "a") throw new Error("send failed");
        },
        hold: () => {
          order.push(`hold ${id}`);
          return false;
        },
      }));
    }
    expect(() => flushEditsBeforeLeave()).not.toThrow();

    expect({ order, logged: logged.mock.calls.length, stored: storedCopyText("notes/a.md") }).toEqual({
      order: ["hold a", "hold b", "store", "send a", "send b"],
      logged: 1,
      stored: "typed, not saved",
    });
  });
});
