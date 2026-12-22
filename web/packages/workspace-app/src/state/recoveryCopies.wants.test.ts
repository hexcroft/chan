// @vitest-environment jsdom
//
// Names a pumped tab takes one at a time (a lost id whose spent record it proves, a run's id its pump attaches and pushes under), at the turn that proves a record: the name whose record is proved in a settle is given back in that same settle, and the next name wanted is asked for then. Nothing settles the names again where the proof leaves nothing to store (a clean tab, a store that refuses the copy), so a name kept past that turn would be kept for the tab's life, and the names behind it never asked for.
//
// Each page here is loaded through `openPage` with replica sync on, over the one jsdom localStorage and one FakeLockManager: the real tab, registry, offers and pump, with the server's part played on the page's document sockets.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { asksFor, copyIdOf, DISK, hubOf, PATH, pumpedPage, pushesOf, queueOf, queuedCopy, tabOf, typeText } from "../__tests__/pumpedPage";
import { closePages, freeze, holdName, plantReplica, pagehide, pageshow, resume, settle, SPENT, watchStorage, type Page, type StorageWatch } from "../__tests__/recoveryHarness";
import { hello, snapshot } from "../__tests__/replicaPump";
import { restoreFromRecovery, serializeForRecovery } from "./replica/replica";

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

function quota(): DOMException {
  return new DOMException("the store is full", "QuotaExceededError");
}

function spentUpTo(id: string): number | null {
  const raw = localStorage.getItem(SPENT + id);
  return raw === null ? null : (JSON.parse(raw) as { upTo: number }).upTo;
}

function unproved(p: Page): { id: string; upTo: number }[] {
  return p.replica.unprovedRetirements(hubOf(p).replica());
}

function status(p: Page) {
  const s = p.copies.copyStatus(tabOf(p).tabLifetimeId);
  return { needed: s.needed, suspended: s.suspended };
}

/// The tab's socket answers its attach at `version`, and the pump is given the time its proof tries are spaced by.
async function goLive(p: Page, version = 1): Promise<void> {
  p.sync!.goLive(p.sync!.lastDocSocket(), version);
  await settle(p);
  await vi.advanceTimersByTimeAsync(1100);
  await settle(p);
}

describe("a name whose record is proved in a settle", () => {
  test("is given back on a tab left clean: an allocator lost while its record could not be stored is free once the record is proved", async () => {
    const b = await pumpedPage(manager, "b");
    const first = copyIdOf(b);
    await goLive(b);
    // The first edit is sent and never answered. The page then sleeps in the back/forward cache, where the browser takes its locks back, while the store refuses the lost allocator's record.
    await typeText(b, `${DISK}one\n`);
    watch.writeFault = (key) => (key === SPENT + first ? quota() : undefined);
    pagehide(b, true);
    manager.evict("b");
    pageshow(b, true);
    await settle(b);
    await vi.advanceTimersByTimeAsync(1100);
    await settle(b);
    // The lost allocator's name is taken again for its record, which the store still refuses.
    const lost = { rekeyed: copyIdOf(b) !== first, queue: queueOf(b, { [first]: "F1" }), holder: manager.holder(lock(first)), record: spentUpTo(first) };
    // The lost run is distrusted, so once its socket has gone quiet the next attach asks for a snapshot. It holds the tab's text with no receipt: the run is dropped unconfirmed and retired, its record still to prove.
    await vi.advanceTimersByTimeAsync(5000);
    await settle(b);
    b.sync!.lastDocSocket().deliver(hello(), snapshot(`${DISK}one\n`, 6, "gap", "unknown"));
    await settle(b);
    const adopted = { queue: queueOf(b), unproved: unproved(b).map((s) => ({ ...s, id: s.id === first ? "F1" : s.id })), holder: manager.holder(lock(first)), record: spentUpTo(first) };
    // The store takes writes again, and the pump's next try proves the record.
    watch.writeFault = null;
    await vi.advanceTimersByTimeAsync(31_000);
    await settle(b);

    expect({ lost, adopted, after: { unproved: unproved(b), record: spentUpTo(first), ...status(b), holder: manager.holder(lock(first)) } }).toEqual({
      lost: { rekeyed: true, queue: ["F1:1"], holder: "b", record: null },
      adopted: { queue: [], unproved: [{ id: "F1", upTo: 1 }], holder: "b", record: null },
      after: { unproved: [], record: 1, needed: false, suspended: false, holder: null },
    });
  });

  test("lets the next name have its turn: a head run under another inherited id is attached and sent though the store refuses the tab's copy", async () => {
    // Another window holds `u` and has stored its record through `u`'s one number. The copy this page resumes was left under `x` by a page that had resumed `v`'s run itself and never sent it; it carries loss evidence of `u`.
    holdName(manager, "other", lock("u"));
    localStorage.setItem(SPENT + "u", JSON.stringify({ format: 2, id: "u", upTo: 1, writtenAt: Date.now() }));
    plantReplica({
      path: PATH, id: "x", copy: serializeForRecovery(restoreFromRecovery(queuedCopy("v"), "x")), lineage: [{ id: "u", upTo: 1 }, { id: "v", upTo: 1 }],
      unverifiedLost: [{ id: "u", key: null, gen: null }],
    });
    const b = await pumpedPage(manager, "b");
    await vi.advanceTimersByTimeAsync(1100);
    await settle(b);
    // `u`'s retirement is proved from the stored record; its name is still wanted for the loss evidence, and `v` waits its turn behind it.
    const resumed = { queue: queueOf(b), unproved: unproved(b), waitingForU: manager.waiting(lock("u")), askedV: asksFor(b, "v"), sockets: b.sync!.docSockets.length };
    // The page is frozen, and the other window lets `u` go meanwhile: the grant reaches this page under its doubt. It wakes while the store refuses every copy.
    freeze(b);
    manager.kill("other");
    await settle(b);
    const frozen = { armed: b.copies.doubtArmed(), holder: manager.holder(lock("u")) };
    watch.writeFault = (key) => (key.startsWith("chan:recovery:") ? quota() : undefined);
    resume(b);
    await settle(b);
    await vi.advanceTimersByTimeAsync(1100);
    await settle(b);
    // The server answers the attach, where the tab made one.
    const socket = b.sync!.docSockets.at(-1);
    if (socket !== undefined) b.sync!.goLive(socket);
    await settle(b);
    await vi.advanceTimersByTimeAsync(1100);
    await settle(b);

    expect({ resumed, frozen, after: { armed: b.copies.doubtArmed(), record: spentUpTo("u"), holderU: manager.holder(lock("u")), askedV: asksFor(b, "v"), holderV: manager.holder(lock("v")), attachedAs: b.sync!.docSockets.map((s) => s.param("client")), pushes: pushesOf(b) } }).toEqual({
      resumed: { queue: ["v:1"], unproved: [], waitingForU: 1, askedV: 0, sockets: 0 },
      frozen: { armed: true, holder: "b" },
      after: { armed: false, record: 1, holderU: null, askedV: 1, holderV: "b", attachedAs: ["v"], pushes: [["v:1"]] },
    });
  });
});
