// @vitest-environment jsdom
//
// The holds closes take on a tab's classic writes. Two closes can hold one
// tab at once: a report the host may still freeze, and the close that came
// after it. Each ends its own hold only, the tab's autosave is armed again
// once no close holds it, and a save the person asks for writes nothing
// while either holds it.
//
// The real tabs module runs over a one-pane layout with fake timers, and the
// file API's write is stood in for, so a test counts each classic write.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import {
  classicWriteSuspended,
  holdClassicWrites,
  releaseClassicWrites,
  saveTab,
  scheduleAutosave,
  type FileTab,
} from "./tabs.svelte";

type WriteAnswer = Awaited<ReturnType<typeof api.write>>;

const WRITTEN = { mtime: 200, mtime_ns: "200000000000" } as WriteAnswer;
const PANE = "pane-test";

/// Stands in for the file API's write, which answers that it wrote.
function writeSpy() {
  return vi.spyOn(api, "write").mockResolvedValue(WRITTEN);
}

let write: ReturnType<typeof writeSpy>;

beforeEach(() => {
  vi.useFakeTimers();
  write = writeSpy();
});

afterEach(() => {
  for (const op of ["op-a", "op-b"]) releaseClassicWrites(op);
  vi.clearAllTimers();
  resetLayout([]);
  vi.useRealTimers();
  vi.restoreAllMocks();
});

/// A one-pane layout holding a classic tab with unsaved text.
function unsaved(): FileTab {
  resetLayout([fileTab({ id: "t1", path: "notes/1.md", content: "unsaved one", saved: "saved\n", savedMtimeNs: "100" })]);
  return readTab("t1")!;
}

function suspended(): boolean {
  return classicWriteSuspended(readTab("t1")!.tabLifetimeId);
}

describe("a tab two closes hold", () => {
  test("stays held when one of them lets go, and is autosaved again only once both have", async () => {
    const t = unsaved();
    holdClassicWrites("op-a", [t.tabLifetimeId]);
    holdClassicWrites("op-b", [t.tabLifetimeId]);
    const timers = vi.getTimerCount();
    releaseClassicWrites("op-b");
    const afterOne = { held: suspended(), armed: vi.getTimerCount() - timers };
    scheduleAutosave(PANE, "t1");
    await vi.advanceTimersByTimeAsync(1_000);
    const whileHeld = write.mock.calls.length;
    releaseClassicWrites("op-a");
    const afterBoth = suspended();
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ afterOne, whileHeld, afterBoth, writes: write.mock.calls.length, saved: readTab("t1")!.saved }).toEqual({
      afterOne: { held: true, armed: 0 },
      whileHeld: 0,
      afterBoth: false,
      writes: 1,
      saved: "unsaved one",
    });
  });

  test("is let go by neither close's end alone, whichever ends first", async () => {
    const t = unsaved();
    holdClassicWrites("op-a", [t.tabLifetimeId]);
    holdClassicWrites("op-b", [t.tabLifetimeId]);
    releaseClassicWrites("op-a");
    const afterFirst = suspended();
    await vi.advanceTimersByTimeAsync(1_000);
    const whileHeld = write.mock.calls.length;
    releaseClassicWrites("op-b");
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ afterFirst, whileHeld, after: [suspended(), write.mock.calls.length] }).toEqual({
      afterFirst: true,
      whileHeld: 0,
      after: [false, 1],
    });
  });

  test("takes no save the person asks for while either close holds it", async () => {
    const t = unsaved();
    holdClassicWrites("op-a", [t.tabLifetimeId]);
    holdClassicWrites("op-b", [t.tabLifetimeId]);
    await saveTab(t);
    releaseClassicWrites("op-a");
    await saveTab(readTab("t1")!);
    const underOne = write.mock.calls.length;
    releaseClassicWrites("op-b");
    await saveTab(readTab("t1")!);

    expect({ underOne, free: write.mock.calls.length, saved: readTab("t1")!.saved }).toEqual({
      underOne: 0,
      free: 1,
      saved: "unsaved one",
    });
  });
});

describe("one close's hold", () => {
  test("taken twice is one hold: its one release lets the tab go", async () => {
    const t = unsaved();
    holdClassicWrites("op-a", [t.tabLifetimeId]);
    holdClassicWrites("op-a", [t.tabLifetimeId]);
    releaseClassicWrites("op-a");
    const released = suspended();
    await vi.advanceTimersByTimeAsync(1_000);

    expect({ released, writes: write.mock.calls.length }).toEqual({ released: false, writes: 1 });
  });

  test("ended by a close that holds nothing changes nothing and arms nothing", () => {
    const t = unsaved();
    holdClassicWrites("op-a", [t.tabLifetimeId]);
    const timers = vi.getTimerCount();
    releaseClassicWrites("op-b");

    expect({ held: suspended(), armed: vi.getTimerCount() - timers }).toEqual({ held: true, armed: 0 });
  });
});
