// @vitest-environment jsdom
//
// The spent records a page load sweeps. A record older than 30 days is removed at app load only under a granted `ifAvailable` take of its id's lock, read again under it, and the lock is then given back. A younger record, a record whose id another window holds, a record a stored copy names (its replica's held ids, its lineage, its loss evidence), and every record when any recovery key or any record cannot be read, are kept: a run some copy may still carry stays fenced.
//
// Each page is loaded through `openPage` over the one jsdom localStorage and one FakeLockManager, with fake timers for its clock.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import {
  closePages,
  holdName,
  openPage,
  plantReplica,
  plantText,
  settle,
  SPENT,
  watchStorage,
  type StorageWatch,
} from "../__tests__/recoveryHarness";
import type { ReplicaCopy } from "./replica/wire";

const PATH = "notes/a.md";
const DAY = 86_400_000;

let manager: FakeLockManager;
let watch: StorageWatch;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
  vi.useFakeTimers();
  watch = watchStorage(manager);
});

afterEach(() => {
  closePages();
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

/// Stores the spent record of `id` as a page that proved it `age` ago left it.
function plantSpent(id: string, upTo: number, age: number): void {
  localStorage.setItem(SPENT + id, JSON.stringify({ format: 2, id, upTo, writtenAt: Date.now() - age }));
}

/// A plain replica copy whose allocator is `clientId`, holding `others` as ids it once numbered under.
function copyHolding(clientId: string, others: string[] = []): ReplicaCopy {
  const fresh = { minted: 0, sentUpTo: 0, landedUpTo: 0, landedEpoch: null };
  const held: ReplicaCopy["held"] = { [clientId]: fresh };
  for (const id of others) held[id] = { minted: 1, sentUpTo: 1, landedUpTo: 0, landedEpoch: null };
  return {
    format: 2, clientId, nextSeq: 1, held, base: null, synced: null, token: null, queue: [], text: "kept\n",
    pendingReset: false, poisoned: false, question: null,
  };
}

async function load(): Promise<void> {
  const p = await openPage(manager, "a");
  await settle(p);
}

describe("an old spent record", () => {
  test("is removed at app load under a granted ifAvailable take of its id, read again under it, and the lock is let go", async () => {
    plantSpent("x", 3, 31 * DAY);
    const p = await openPage(manager, "a");
    await settle(p);

    expect({
      record: localStorage.getItem(SPENT + "x"),
      asked: p.locks.requests.filter((r) => r.name === "chan:copy:x").map((r) => r.ifAvailable),
      removed: watch.ops.filter((o) => o.op === "remove" && o.key === SPENT + "x").map((o) => o.holder),
      holder: manager.holder("chan:copy:x"),
    }).toEqual({ record: null, asked: [true], removed: ["a"], holder: null });
  });
});

describe("a spent record is kept", () => {
  test("at 29 days", async () => {
    plantSpent("x", 3, 29 * DAY);
    await load();
    expect(localStorage.getItem(SPENT + "x")).not.toBeNull();
  });

  test("while another window holds its id", async () => {
    plantSpent("x", 3, 31 * DAY);
    holdName(manager, "w", "chan:copy:x");
    await load();
    expect({ record: localStorage.getItem(SPENT + "x") !== null, removed: watch.ops.filter((o) => o.op === "remove").length }).toEqual({ record: true, removed: 0 });
  });

  test.each([
    ["held in a stored replica", () => plantReplica({ path: PATH, id: "c", copy: copyHolding("c", ["x"]), lineage: [] })],
    ["in a stored copy's lineage", () => plantText({ path: PATH, id: "c", keyGen: 1, text: "kept\n", lineage: [{ id: "x", upTo: 3 }] })],
    ["in a stored copy's loss evidence", () => plantReplica({ path: PATH, id: "c", copy: copyHolding("c"), lineage: [], unverifiedLost: [{ id: "x", key: null, gen: null }] })],
  ])("while its id is named %s", async (_where, plant) => {
    plantSpent("x", 3, 31 * DAY);
    plant();
    await load();
    expect(localStorage.getItem(SPENT + "x")).not.toBeNull();
  });

  test("while a recovery key cannot be read", async () => {
    plantSpent("x", 3, 31 * DAY);
    const unread = plantText({ path: PATH, id: "c", keyGen: 1, text: "kept\n" });
    watch.readFault = (key) => key === unread;
    await load();
    watch.readFault = null;
    expect(localStorage.getItem(SPENT + "x")).not.toBeNull();
  });

  test("while another spent record cannot be read", async () => {
    plantSpent("x", 3, 31 * DAY);
    localStorage.setItem(SPENT + "y", "not a record");
    await load();
    expect({ x: localStorage.getItem(SPENT + "x") !== null, y: localStorage.getItem(SPENT + "y") }).toEqual({ x: true, y: "not a record" });
  });
});
