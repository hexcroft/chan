// The close barrier: one close holds it at a time, by its op id, over the whole page or over named lifetimes and panes; only that op lowers it, and only that op's own steps pass the refusal while it is up. Its hooks hear of every raise and every lower that moved it, in the call that moved it.

import { afterEach, describe, expect, test, vi } from "vitest";

import {
  closeBarrierOp,
  closeBarrierRefuses,
  isLifetimeFrozen,
  isPageFrozen,
  lowerCloseBarrier,
  onCloseBarrierMoved,
  raiseCloseBarrier,
} from "./closeBarrier.svelte";

const targets = (lifetimes: string[], panes: string[] = []) => ({
  kind: "targets" as const,
  lifetimes: new Set(lifetimes),
  panes: new Set(panes),
});

afterEach(() => {
  const op = closeBarrierOp();
  if (op !== null) lowerCloseBarrier(op);
});

describe("raising and lowering", () => {
  test("with no barrier nothing is frozen and nothing is refused", () => {
    expect({
      op: closeBarrierOp(),
      page: isPageFrozen(),
      lifetime: isLifetimeFrozen("tab-a"),
      refused: closeBarrierRefuses({ lifetimes: ["tab-a"], panes: ["pane-a"], pageWide: true }),
    }).toEqual({ op: null, page: false, lifetime: false, refused: false });
  });

  test("the op that raised the barrier holds it until it lowers it", () => {
    raiseCloseBarrier("op-1", { kind: "page" });
    const up = { op: closeBarrierOp(), page: isPageFrozen() };
    lowerCloseBarrier("op-1");

    expect({ up, down: { op: closeBarrierOp(), page: isPageFrozen() } }).toEqual({
      up: { op: "op-1", page: true },
      down: { op: null, page: false },
    });
  });

  test("a lower by another op changes nothing", () => {
    raiseCloseBarrier("op-1", targets(["tab-a"]));
    lowerCloseBarrier("op-2");

    expect({ op: closeBarrierOp(), frozen: isLifetimeFrozen("tab-a") }).toEqual({ op: "op-1", frozen: true });
  });

  test("a raise by another op while one holds the barrier throws and leaves the holder's barrier", () => {
    raiseCloseBarrier("op-1", targets(["tab-a"]));

    expect(() => raiseCloseBarrier("op-2", { kind: "page" })).toThrow();
    expect({ op: closeBarrierOp(), page: isPageFrozen(), a: isLifetimeFrozen("tab-a") }).toEqual({
      op: "op-1",
      page: false,
      a: true,
    });
  });

  test("a raise by the op that holds the barrier replaces its scope", () => {
    raiseCloseBarrier("op-1", targets(["tab-a"]));
    raiseCloseBarrier("op-1", targets(["tab-b"]));

    expect({ op: closeBarrierOp(), a: isLifetimeFrozen("tab-a"), b: isLifetimeFrozen("tab-b") }).toEqual({
      op: "op-1",
      a: false,
      b: true,
    });
  });

  test("the scope is the one given at the raise, whatever its sets hold later", () => {
    const scope = targets(["tab-a"], ["pane-a"]);
    raiseCloseBarrier("op-1", scope);
    scope.lifetimes.add("tab-b");
    scope.panes.add("pane-b");

    expect({ b: isLifetimeFrozen("tab-b"), paneB: closeBarrierRefuses({ panes: ["pane-b"] }) }).toEqual({
      b: false,
      paneB: false,
    });
  });
});

describe("a page barrier", () => {
  test("freezes every lifetime and refuses every touch, the empty one included", () => {
    raiseCloseBarrier("op-1", { kind: "page" });

    expect({
      lifetime: isLifetimeFrozen("any-tab"),
      empty: closeBarrierRefuses({}),
      lifetime_touch: closeBarrierRefuses({ lifetimes: ["any-tab"] }),
      pane_touch: closeBarrierRefuses({ panes: ["any-pane"] }),
    }).toEqual({ lifetime: true, empty: true, lifetime_touch: true, pane_touch: true });
  });

  test("lets through the op that holds it, and no other", () => {
    raiseCloseBarrier("op-1", { kind: "page" });

    expect({ own: closeBarrierRefuses({ panes: ["pane-a"] }, "op-1"), other: closeBarrierRefuses({ panes: ["pane-a"] }, "op-2") }).toEqual({
      own: false,
      other: true,
    });
  });
});

describe("a targets barrier", () => {
  test("freezes the lifetimes it names and no other, and does not freeze the page", () => {
    raiseCloseBarrier("op-1", targets(["tab-a"], ["pane-a"]));

    expect({ a: isLifetimeFrozen("tab-a"), b: isLifetimeFrozen("tab-b"), page: isPageFrozen() }).toEqual({
      a: true,
      b: false,
      page: false,
    });
  });

  test("refuses a touch of a lifetime or a pane it names, and of the whole page", () => {
    raiseCloseBarrier("op-1", targets(["tab-a"], ["pane-a"]));

    expect({
      lifetime: closeBarrierRefuses({ lifetimes: ["tab-b", "tab-a"] }),
      pane: closeBarrierRefuses({ panes: ["pane-b", "pane-a"] }),
      pageWide: closeBarrierRefuses({ pageWide: true }),
    }).toEqual({ lifetime: true, pane: true, pageWide: true });
  });

  test("lets through a touch outside it, and its own op's touch inside it", () => {
    raiseCloseBarrier("op-1", targets(["tab-a"], ["pane-a"]));

    expect({
      outside: closeBarrierRefuses({ lifetimes: ["tab-b"], panes: ["pane-b"] }),
      empty: closeBarrierRefuses({}),
      own: closeBarrierRefuses({ lifetimes: ["tab-a"], panes: ["pane-a"], pageWide: true }, "op-1"),
      other: closeBarrierRefuses({ lifetimes: ["tab-a"] }, "op-2"),
    }).toEqual({ outside: false, empty: false, own: false, other: true });
  });
});

describe("the barrier's hooks", () => {
  test("run in the call that raises or lowers it, with the barrier already moved, and not at a lower by another op", () => {
    const seen: Array<string | null> = [];
    const stop = onCloseBarrierMoved(() => seen.push(closeBarrierOp()));
    try {
      raiseCloseBarrier("op-1", { kind: "page" });
      const atRaise = [...seen];
      lowerCloseBarrier("op-2");
      lowerCloseBarrier("op-1");
      lowerCloseBarrier("op-1");

      expect({ atRaise, all: seen }).toEqual({ atRaise: ["op-1"], all: ["op-1", null] });
    } finally {
      stop();
    }
  });

  test("a hook that throws leaves the barrier moved and the other hooks run", () => {
    const error = vi.spyOn(console, "error").mockImplementation(() => {});
    let heard = 0;
    const stops = [onCloseBarrierMoved(() => {
      throw new Error("hook");
    }), onCloseBarrierMoved(() => (heard += 1))];
    try {
      raiseCloseBarrier("op-1", { kind: "page" });

      expect({ op: closeBarrierOp(), heard, logged: error.mock.calls.length }).toEqual({ op: "op-1", heard: 1, logged: 1 });
    } finally {
      for (const stop of stops) stop();
      error.mockRestore();
    }
  });
});
