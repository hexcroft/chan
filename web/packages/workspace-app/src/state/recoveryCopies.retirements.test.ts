// @vitest-environment jsdom
//
// Runs a resumed copy names that no queue carries any more. A page that dropped a run unconfirmed (at a reset, or after losing its lock) leaves its numbers in the lineage of every copy it writes after, and the page that resumes such a copy holds them as retirements to prove before it sends anything. The id they are under is often neither the copy's nor the resuming load's: it is proved from a spent record already stored, or under its own name, taken in its turn, and the tab waits, saying so, while another window holds that name.
//
// Each page here is loaded through `openPage` with replica sync on, over the one jsdom localStorage and one FakeLockManager: the real tab, registry, offers and pump, with the server's part played on the page's document sockets.

import { ChangeSet } from "@codemirror/state";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import {
  asksFor,
  CAP,
  copyIdOf,
  DISK,
  hubOf,
  PATH,
  pumpedPage,
  pushesOf,
  queueOf,
  queuedCopy,
  TAB,
  tabOf,
  typeText,
} from "../__tests__/pumpedPage";
import { closePages, holdName, openPage, pagehide, pageshow, plantReplica, settle, SPENT, watchStorage, type Page, type StorageWatch } from "../__tests__/recoveryHarness";
import { hello, L1, snapshot } from "../__tests__/replicaPump";
import { applyLocalTransaction, loadReplica, restoreFromRecovery, serializeForRecovery } from "./replica/replica";
import type { ReplicaCopy } from "./replica/wire";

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

function lock(id: string): string {
  return `chan:copy:${id}`;
}

function record(id: string, upTo: number): string {
  return JSON.stringify({ format: 2, id, upTo, writtenAt: Date.now() });
}

function unproved(p: Page): { id: string; upTo: number }[] {
  return p.replica.unprovedRetirements(hubOf(p).replica());
}

/// Every run the tab's replica holds as retired, proved or not, with `names` standing for ids a test cannot spell.
function retired(p: Page, names: Record<string, string> = {}): string[] {
  return [...hubOf(p).replica().retired].map(([id, upTo]) => `${names[id] ?? id}:${upTo}`);
}

/// The tab's socket answers its attach at `version`, and the pump is given the time its proof tries are spaced by.
async function goLive(p: Page, version = 1): Promise<void> {
  p.sync!.goLive(p.sync!.lastDocSocket(), version);
  await settle(p);
  await vi.advanceTimersByTimeAsync(1100);
  await settle(p);
}

/// Window "b" resumes the copy a closed page left under "x", whose queue holds x:1 and whose lineage is `lineage`.
async function resume(lineage: { id: string; upTo: number }[]): Promise<Page> {
  plantReplica({ path: PATH, id: "x", copy: queuedCopy("x"), lineage });
  return pumpedPage(manager, "b");
}

describe("a spent record under a name the tab does not hold", () => {
  async function page(): Promise<{ p: Page; lifetime: string }> {
    const p = await openPage(manager, "a");
    p.harness.resetLayout([p.harness.fileTab({ id: TAB, path: PATH, content: "saved\n", saved: "saved\n" })]);
    await settle(p);
    return { p, lifetime: tabOf(p).tabLifetimeId };
  }

  test("proves a retired number only where a stored record reads whole and covers it, writing nothing and asking for no lock", async () => {
    const { p, lifetime } = await page();
    const proves = (): boolean => p.copies.proveSpentHeld(lifetime, "z", 2);
    const absent = proves();
    localStorage.setItem(SPENT + "z", record("z", 1));
    const lower = proves();
    localStorage.setItem(SPENT + "z", record("y", 9));
    const anothers = proves();
    localStorage.setItem(SPENT + "z", "{not json");
    const corrupt = proves();
    localStorage.setItem(SPENT + "z", record("z", 2));
    const mark = watch.ops.length;
    const covered = proves();
    watch.readFault = (key) => key === SPENT + "z";
    const unreadable = proves();
    watch.readFault = null;

    expect({ absent, lower, anothers, corrupt, covered, unreadable, written: watch.ops.slice(mark).length, asked: asksFor(p, "z") }).toEqual({
      absent: false, lower: false, anothers: false, corrupt: false, covered: true, unreadable: false, written: 0, asked: 0,
    });
  });

  test("proves nothing from a stored record while a doubt is armed, and does again once the wake check ends it", async () => {
    const { p, lifetime } = await page();
    localStorage.setItem(SPENT + "z", record("z", 2));
    pagehide(p, true);
    const inDoubt = { armed: p.copies.doubtArmed(), proved: p.copies.proveSpentHeld(lifetime, "z", 2) };
    pageshow(p, true);
    await settle(p);

    expect({ inDoubt, after: { armed: p.copies.doubtArmed(), proved: p.copies.proveSpentHeld(lifetime, "z", 2) } }).toEqual({
      inDoubt: { armed: true, proved: false },
      after: { armed: false, proved: true },
    });
  });

  test("asked twice for one name by one caller, takes it once and tells that caller once, for a name to take and for its own allocator alike", async () => {
    const { p, lifetime } = await page();
    const own = p.copies.copyFieldsOf(lifetime).copyId!;
    const told = { z: 0, own: 0 };
    const z = (): void => void (told.z += 1);
    const mine = (): void => void (told.own += 1);
    p.copies.wantName(lifetime, "z", z);
    p.copies.wantName(lifetime, "z", z);
    p.copies.wantName(lifetime, own, mine);
    p.copies.wantName(lifetime, own, mine);
    await settle(p);

    expect({ told, asked: asksFor(p, "z") }).toEqual({ told: { z: 1, own: 1 }, asked: 1 });
  });

  test("still writes the record of a name the tab holds", async () => {
    const { p, lifetime } = await page();
    const own = p.copies.copyFieldsOf(lifetime).copyId!;

    expect(p.copies.proveSpentHeld(lifetime, own, 3)).toBe(true);
    expect((JSON.parse(localStorage.getItem(SPENT + own)!) as { upTo: number }).upTo).toBe(3);
  });
});

describe("a resumed copy whose lineage names a run dropped under another id", () => {
  test("with a lineage of its own id alone, sends its queued run once the socket is live", async () => {
    const b = await resume([{ id: "x", upTo: 1 }]);
    await goLive(b);

    expect({ queue: queueOf(b), unproved: unproved(b), pushes: pushesOf(b) }).toEqual({ queue: ["x:1"], unproved: [], pushes: [["x:1"]] });
  });

  test("with that id's record already stored through its number, sends its queued run without asking for the id's name", async () => {
    localStorage.setItem(SPENT + "w", record("w", 2));
    const b = await resume([{ id: "w", upTo: 2 }, { id: "x", upTo: 1 }]);
    const resumed = { queue: queueOf(b), retired: retired(b) };
    await goLive(b);

    expect({ resumed, unproved: unproved(b), pushes: pushesOf(b), asked: asksFor(b, "w"), suspended: b.copies.copyStatus(tabOf(b).tabLifetimeId).suspended }).toEqual({
      resumed: { queue: ["x:1"], retired: ["w:2"] },
      unproved: [],
      pushes: [["x:1"]],
      asked: 0,
      suspended: false,
    });
  });

  test("with that id free and no record of it stored, takes its name, proves its record under it and sends its queued run", async () => {
    const b = await resume([{ id: "w", upTo: 2 }, { id: "x", upTo: 1 }]);
    const resumed = { queue: queueOf(b), retired: retired(b) };
    await goLive(b);
    const writes = watch.ops.filter((o) => o.op === "set" && o.key === SPENT + "w").map((o) => o.holder);

    expect({ resumed, unproved: unproved(b), pushes: pushesOf(b), asked: asksFor(b, "w") > 0, writes, upTo: (JSON.parse(localStorage.getItem(SPENT + "w") ?? "{}") as { upTo?: number }).upTo }).toEqual({
      resumed: { queue: ["x:1"], retired: ["w:2"] },
      unproved: [],
      pushes: [["x:1"]],
      asked: true,
      writes: ["b"],
      upTo: 2,
    });
  });

  test("with a stored record of that id that cannot be read, sends nothing: the record covers nothing and is left as it is", async () => {
    localStorage.setItem(SPENT + "w", "{not json");
    const b = await resume([{ id: "w", upTo: 2 }, { id: "x", upTo: 1 }]);
    await goLive(b);
    await vi.advanceTimersByTimeAsync(31_000);
    await settle(b);

    expect({ unproved: unproved(b), pushes: pushesOf(b), record: localStorage.getItem(SPENT + "w"), status: b.tabDocs.replicaReading(TAB)?.status }).toEqual({
      unproved: [{ id: "w", upTo: 2 }], pushes: [], record: "{not json", status: "unsaved",
    });
  });

  test("with that id held by another window, waits for it, saying so, and sends once that window lets it go", async () => {
    holdName(manager, "w", lock("w"));
    const b = await resume([{ id: "w", upTo: 2 }, { id: "x", upTo: 1 }]);
    await goLive(b);
    const lifetime = tabOf(b).tabLifetimeId;
    const reading = b.tabDocs.replicaReading(TAB);
    const waiting = {
      pushes: pushesOf(b), unproved: unproved(b), suspended: b.copies.copyStatus(lifetime).suspended, stranded: b.copies.copyStatus(lifetime).stranded,
      awaitingOwner: reading?.awaitingOwner, sizeBlocked: reading?.sizeBlocked, status: reading?.status, holder: manager.holder(lock("w")),
    };
    manager.kill("w");
    await settle(b);
    await vi.advanceTimersByTimeAsync(1100);
    await settle(b);

    expect({ waiting, after: { pushes: pushesOf(b), unproved: unproved(b), suspended: b.copies.copyStatus(lifetime).suspended, awaitingOwner: b.tabDocs.replicaReading(TAB)?.awaitingOwner } }).toEqual({
      waiting: { pushes: [], unproved: [{ id: "w", upTo: 2 }], suspended: true, stranded: false, awaitingOwner: "w", sizeBlocked: null, status: "unsaved", holder: "w" },
      after: { pushes: [["x:1"]], unproved: [], suspended: false, awaitingOwner: null },
    });
  });

  test("with two such ids, the first held by another window, asks for one name at a time: the second waits its turn, is proved from a record stored meanwhile, and the run goes once both are proved", async () => {
    holdName(manager, "o", lock("v"));
    const b = await resume([{ id: "v", upTo: 3 }, { id: "w", upTo: 2 }, { id: "x", upTo: 1 }]);
    await goLive(b);
    await vi.advanceTimersByTimeAsync(31_000);
    await settle(b);
    // `w` is free, but the request for `v` is still out, so `w` is not asked for.
    const inTurn = { askedV: asksFor(b, "v"), askedW: asksFor(b, "w"), unproved: unproved(b), pushes: pushesOf(b) };
    localStorage.setItem(SPENT + "w", record("w", 2));
    await vi.advanceTimersByTimeAsync(31_000);
    await settle(b);
    const waiting = { askedW: asksFor(b, "w"), pushes: pushesOf(b), unproved: unproved(b) };
    manager.kill("o");
    await settle(b);
    await vi.advanceTimersByTimeAsync(1100);
    await settle(b);

    expect({ inTurn, waiting, after: { pushes: pushesOf(b), unproved: unproved(b) } }).toEqual({
      inTurn: { askedV: 1, askedW: 0, unproved: [{ id: "v", upTo: 3 }, { id: "w", upTo: 2 }], pushes: [] },
      waiting: { askedW: 0, pushes: [], unproved: [{ id: "v", upTo: 3 }] },
      after: { pushes: [["x:1"]], unproved: [] },
    });
  });
});

describe("a retired run proved from a record stored while another window holds its name", () => {
  /// The copy a page left under "x" after it had resumed a copy of "a" itself: a:1 inherited and still queued, then its own x:1.
  function twoRunCopy(): ReplicaCopy {
    const loaded = loadReplica({
      workspaceWindow: true, draft: false, editableText: true, content: DISK, authorityEpoch: L1, authorityVersion: 1, mtimeNs: "2000", maxEditableBytes: CAP,
    }, "a");
    const first = applyLocalTransaction(loaded, ChangeSet.of({ from: 0, insert: "A" }, DISK.length)).replica;
    const onX = restoreFromRecovery(serializeForRecovery(first), "x", [{ id: "a", upTo: 1 }]);
    const len = onX.state.doc.length;
    return serializeForRecovery(applyLocalTransaction(onX, ChangeSet.of({ from: len, insert: "X" }, len)).replica);
  }

  /// Lets `seconds` pass a second at a time, playing the server meanwhile: the attach of each socket the tab opens is answered at the head, and each push is landed.
  async function pass(p: Page, seconds: number): Promise<void> {
    const landed = new Map<unknown, number>();
    let head = 1;
    for (let i = 0; i < seconds; i += 1) {
      await vi.advanceTimersByTimeAsync(1000);
      await settle(p);
      const socket = p.sync!.docSockets.at(-1);
      if (socket === undefined) continue;
      if (!landed.has(socket)) {
        landed.set(socket, 0);
        p.sync!.goLive(socket, head);
        await settle(p);
      }
      if (socket.pushes().length > landed.get(socket)!) {
        landed.set(socket, socket.pushes().length);
        head += p.sync!.land(socket).updates.length;
        await settle(p);
      }
    }
  }

  function state(p: Page) {
    const reading = p.tabDocs.replicaReading(TAB);
    return {
      unproved: unproved(p), pushes: pushesOf(p), suspended: p.copies.copyStatus(tabOf(p).tabLifetimeId).suspended,
      awaitingOwner: reading?.awaitingOwner ?? null, waitingForV: manager.waiting(lock("v")),
    };
  }

  test("gives up the request for that name: the tab that was sending under the claim's id no longer says it is suspended", async () => {
    holdName(manager, "o", lock("v"));
    const b = await resume([{ id: "v", upTo: 3 }, { id: "x", upTo: 1 }]);
    await goLive(b);
    const before = state(b);
    // Window "o" keeps `v` and stores its record through the retired number.
    localStorage.setItem(SPENT + "v", record("v", 3));
    await pass(b, 32);

    expect({ before, after: state(b), holder: manager.holder(lock("v")) }).toEqual({
      before: { unproved: [{ id: "v", upTo: 3 }], pushes: [], suspended: true, awaitingOwner: "v", waitingForV: 1 },
      after: { unproved: [], pushes: [["x:1"]], suspended: false, awaitingOwner: null, waitingForV: 0 },
      holder: "o",
    });
  });

  test("lets the next name have its turn: a head run under another inherited id is attached and sent while that window still holds the retired id", async () => {
    holdName(manager, "o", lock("v"));
    plantReplica({ path: PATH, id: "x", copy: twoRunCopy(), lineage: [{ id: "a", upTo: 1 }, { id: "v", upTo: 3 }, { id: "x", upTo: 1 }] });
    const b = await pumpedPage(manager, "b");
    await pass(b, 2);
    const before = { ...state(b), queue: queueOf(b), askedA: asksFor(b, "a"), sockets: b.sync!.docSockets.length };
    localStorage.setItem(SPENT + "v", record("v", 3));
    await pass(b, 32);

    expect({ before, after: { ...state(b), askedA: asksFor(b, "a"), attachedAs: b.sync!.docSockets.slice(0, 2).map((s) => s.param("client")) }, holder: manager.holder(lock("v")) }).toEqual({
      before: { unproved: [{ id: "v", upTo: 3 }], pushes: [], suspended: true, awaitingOwner: "a", waitingForV: 1, queue: ["a:1", "x:1"], askedA: 0, sockets: 0 },
      after: { unproved: [], pushes: [["a:1"], ["x:1"]], suspended: false, awaitingOwner: null, waitingForV: 0, askedA: 1, attachedAs: ["a", "x"] },
      holder: "o",
    });
  });
});

describe("the same lineage from copies the pages wrote themselves", () => {
  test("a page that dropped a resumed run at a reset and closed with its own edit unconfirmed leaves a copy whose next load sends that edit", async () => {
    // Page A left a:1 queued.
    plantReplica({ path: PATH, id: "a", copy: queuedCopy("a"), lineage: [{ id: "a", upTo: 1 }] });
    const b = await pumpedPage(manager, "b");
    // B attached under a. The server answers with a snapshot that already holds T and no receipt: the run is dropped unconfirmed, retired and its record proved under a's name, which B then lets go.
    b.sync!.lastDocSocket().deliver(hello(), snapshot(`X${DISK}`, 5, "gap", "unknown"));
    await settle(b);
    const idB = copyIdOf(b);
    const afterReset = { queue: queueOf(b), retired: retired(b), unproved: unproved(b), record: localStorage.getItem(SPENT + "a") !== null };
    // B's person types; the edit takes B's allocator's first number and is never answered.
    await typeText(b, `X${DISK}more\n`);
    b.copies.storeCopyNow(tabOf(b).tabLifetimeId);
    await settle(b);
    const left = { queue: queueOf(b, { [idB]: "B" }) };
    manager.kill("b");

    const c = await pumpedPage(manager, "c");
    const names = { [idB]: "B" };
    const resumed = { text: hubOf(c).text(), queue: queueOf(c, names), retired: retired(c, names) };
    await goLive(c, 5);

    expect({ afterReset, left, resumed, pushes: pushesOf(c, names), unproved: unproved(c), asked: asksFor(c, "a") }).toEqual({
      afterReset: { queue: [], retired: ["a:1"], unproved: [], record: true },
      left: { queue: ["B:1"] },
      resumed: { text: `X${DISK}more\n`, queue: ["B:1"], retired: ["a:1"] },
      pushes: [["B:1"]],
      unproved: [],
      asked: 0,
    });
  });

  test("a page that lost its allocator, proved the lost run spent, dropped it at a reset and closed with an edit under its next allocator leaves a copy whose next load sends that edit", async () => {
    const b = await pumpedPage(manager, "b");
    const first = copyIdOf(b);
    await goLive(b);
    // B's first edit is sent and never answered; B then sleeps in the back/forward cache, where the browser takes its locks back.
    await typeText(b, `${DISK}one\n`);
    pagehide(b, true);
    manager.evict("b");
    pageshow(b, true);
    await settle(b);
    await vi.advanceTimersByTimeAsync(1100);
    await settle(b);
    const second = copyIdOf(b);
    const names = { [first]: "F1", [second]: "F2" };
    const lost = { rekeyed: second !== first, queue: queueOf(b, names), record: localStorage.getItem(SPENT + first) !== null };
    // The lost run is distrusted, so once the socket that carried it has gone quiet the next attach asks for a snapshot; it holds T with no receipt, and the run is dropped unconfirmed.
    await vi.advanceTimersByTimeAsync(5000);
    await settle(b);
    b.sync!.lastDocSocket().deliver(hello(), snapshot(`${DISK}one\n`, 6, "gap", "unknown"));
    await settle(b);
    await typeText(b, `${DISK}one\ntwo\n`);
    b.copies.storeCopyNow(tabOf(b).tabLifetimeId);
    await settle(b);
    const left = { queue: queueOf(b, names), retired: retired(b, names) };
    manager.kill("b");

    const c = await pumpedPage(manager, "c");
    const resumed = { text: hubOf(c).text(), queue: queueOf(c, names), retired: retired(c, names) };
    await goLive(c, 6);

    expect({ lost, left, resumed, pushes: pushesOf(c, names), unproved: unproved(c) }).toEqual({
      lost: { rekeyed: true, queue: ["F1:1"], record: true },
      left: { queue: ["F2:1"], retired: ["F1:1"] },
      resumed: { text: `${DISK}one\ntwo\n`, queue: ["F2:1"], retired: ["F1:1"] },
      pushes: [["F2:1"]],
      unproved: [],
    });
  });
});
