// @vitest-environment jsdom
//
// Every mounted body of a tab registers its own member: its send, its hold
// and its pending check. A tab id can hold two members at once (a move's old
// body still up beside the new one), and each holds input of its own, so the
// hold, the pending check and the send run every member, and removing one
// leaves the others registered.

import { afterEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");

import { fileTab, resetLayout } from "../__tests__/tabs";
import {
  editFlushTabIds,
  holdTabEdits,
  registerPendingEditFlush,
  sendTabEdits,
  tabInputPending,
  type PendingEditFlush,
} from "./tabs.svelte";

const TAB = "tab-a";
const removals: Array<() => void> = [];

afterEach(() => {
  for (const remove of removals.splice(0)) remove();
  vi.restoreAllMocks();
  resetLayout([]);
});

/// A member that counts its calls and answers `hold` and `pending` as given.
function member(answers: { hold?: boolean | Error; pending?: boolean | Error; send?: Error } = {}) {
  const calls = { send: 0, hold: 0, pending: 0 };
  const answer = (a: boolean | Error | undefined): boolean => {
    if (a instanceof Error) throw a;
    return a === true;
  };
  const flush: PendingEditFlush = {
    send: () => {
      calls.send += 1;
      if (answers.send !== undefined) throw answers.send;
    },
    hold: () => {
      calls.hold += 1;
      return answer(answers.hold);
    },
    pending: () => {
      calls.pending += 1;
      return answer(answers.pending);
    },
  };
  return { flush, calls };
}

function register(flush: PendingEditFlush): () => void {
  const remove = registerPendingEditFlush(TAB, flush);
  removals.push(remove);
  return remove;
}

describe("the members of one tab", () => {
  test("every member holds, and input one of them kept unread makes the hold true", () => {
    resetLayout([fileTab({ id: TAB, path: "a.md" })]);
    const first = member({ hold: true });
    const second = member({ hold: false });
    register(first.flush);
    register(second.flush);

    expect({ held: holdTabEdits(TAB), first: first.calls.hold, second: second.calls.hold }).toEqual({ held: true, first: 1, second: 1 });
  });

  test("a hold that throws counts as input unread, and the members after it still hold", () => {
    resetLayout([fileTab({ id: TAB, path: "a.md" })]);
    vi.spyOn(console, "error").mockImplementation(() => {});
    const first = member({ hold: new Error("hold failed") });
    const second = member({ hold: false });
    register(first.flush);
    register(second.flush);

    expect({ held: holdTabEdits(TAB), second: second.calls.hold }).toEqual({ held: true, second: 1 });
  });

  test("input pending in any member is pending for the tab", () => {
    resetLayout([fileTab({ id: TAB, path: "a.md" })]);
    register(member({ pending: true }).flush);
    register(member({ pending: false }).flush);

    expect(tabInputPending(TAB)).toBe(true);
  });

  test("removing the newer member leaves the older one registered, and removing both leaves none", () => {
    resetLayout([fileTab({ id: TAB, path: "a.md" })]);
    const removeOlder = register(member({ pending: true, hold: true }).flush);
    const removeNewer = register(member().flush);

    removeNewer();
    const afterNewer = { ids: editFlushTabIds().includes(TAB), pending: tabInputPending(TAB), held: holdTabEdits(TAB) };
    removeOlder();

    expect({ afterNewer, afterBoth: { ids: editFlushTabIds().includes(TAB), pending: tabInputPending(TAB), held: holdTabEdits(TAB) } })
      .toEqual({ afterNewer: { ids: true, pending: true, held: true }, afterBoth: { ids: false, pending: false, held: false } });
  });

  test("every member sends, and a send that throws reaches the caller once the others have sent", () => {
    resetLayout([fileTab({ id: TAB, path: "a.md" })]);
    const failure = new Error("send failed");
    const first = member({ send: failure });
    const second = member();
    register(first.flush);
    register(second.flush);

    let thrown: unknown = null;
    try {
      sendTabEdits(TAB);
    } catch (err) {
      thrown = err;
    }

    expect({ thrown, first: first.calls.send, second: second.calls.send }).toEqual({ thrown: failure, first: 1, second: 1 });
  });
});
