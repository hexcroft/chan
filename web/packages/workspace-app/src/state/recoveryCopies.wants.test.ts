// @vitest-environment jsdom
//
// Names a pumped tab takes one at a time (a lost id whose spent record it proves, a run's id its pump attaches and pushes under), at the turn that proves a record: the name whose record is proved in a settle is given back in that same settle, and the next name wanted is asked for then. Nothing settles the names again where the proof leaves nothing to store (a clean tab, a store that refuses the copy), so a name kept past that turn would be kept for the tab's life, and the names behind it never asked for.
//
// Each page here is loaded through `openPage` over the one jsdom localStorage and one FakeLockManager. The first block's pages have replica sync on: the real tab, registry, offers and pump, with the server's part played on the page's document sockets. The last block binds its tab to a hub with no pump (`replicaHost`), so nothing but the registry acts on its names.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { asksFor, copyIdOf, DISK, hubOf, PATH, pumpedPage, pushesOf, queueOf, queuedCopy, TAB, tabOf, typeText } from "../__tests__/pumpedPage";
import { closePages, freeze, holdName, openPage, plantReplica, pagehide, pageshow, replicaHost, resume, settle, SPENT, watchStorage, type Page, type StorageWatch } from "../__tests__/recoveryHarness";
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

describe("records owed under the names a lifetime takes", () => {
  /// The spent record stored for `id`, as the number it covers, with the window that held `id`'s lock at each write of it.
  function spent(id: string): { upTo: number | null; writers: Array<string | null> } {
    return { upTo: spentUpTo(id), writers: watch.ops.filter((o) => o.op === "set" && o.key === SPENT + id).map((o) => o.holder) };
  }

  /// The ids the latest copy written names as lost.
  function lostInLastCopy(): string[] {
    const op = watch.ops.filter((o) => o.op === "set" && o.key.startsWith("chan:recovery:")).at(-1);
    const value = op?.value === undefined ? null : (JSON.parse(op.value) as { unverifiedLost: Array<{ id: string }> });
    return value?.unverifiedLost.map((x) => x.id) ?? [];
  }

  /// A tab of PATH bound to a hub with no pump, which resumed under the claim's hold the copy another page load left under `x`: its run `x:1` queued and the run `u:1` retired above it. That copy names `x` and `u` as lost, so both records are owed: `x`'s under the claim's hold the lifetime keeps, `u`'s under `u`'s own name, taken in its turn and held (its request waits while another window holds it). The store refused both records until now and takes them again, so the next settle proves `x` first and `u` after it.
  async function owingTwo(): Promise<{ p: Page; lifetime: string }> {
    const p = await openPage(manager, "a");
    const host = replicaHost(p);
    p.harness.resetLayout([p.harness.fileTab({ id: TAB, path: PATH, content: DISK, saved: DISK })]);
    await settle(p);
    const lifetime = tabOf(p).tabLifetimeId;
    const copy = queuedCopy("x");
    const lineage = [{ id: "u", upTo: 1 }, { id: "x", upTo: 1 }];
    const lost = [{ id: "x", key: null, gen: null }, { id: "u", key: null, gen: null }];
    const xKey = plantReplica({ path: PATH, id: "x", copy, lineage, unverifiedLost: lost });
    watch.writeFault = (key) => (key.startsWith(SPENT) ? quota() : undefined);
    const hold = await p.copies.pageLockManager()!.take(lock("x"), {}, { ifAvailable: true });
    host.bind(TAB, p.replica.restoreFromRecovery(copy, copyIdOf(p), lineage), {}, 2);
    p.copies.adoptClaimHold(lifetime, "x", hold!, { key: xKey, gen: 1, value: localStorage.getItem(xKey)!, unverifiedLost: lost });
    p.copies.storeCopyNow(lifetime);
    await settle(p);
    watch.writeFault = null;
    return { p, lifetime };
  }

  /// Runs `act` inside the telling of the first copy of `lifetime` stored from now on.
  function atFirstStore(p: Page, lifetime: string, act: () => void): void {
    let done = false;
    p.copies.onLifetimeChange((event, id) => {
      if (event !== "stored" || id !== lifetime || done) return;
      done = true;
      act();
    });
  }

  /// A caller asks for the name of another run, which settles the lifetime's names: the settle proves what is owed.
  function settleNames(p: Page, lifetime: string): void {
    p.copies.wantName(lifetime, "v", () => {});
  }

  /// Counts, when called, the page's reactive map writes keyed by `lifetime` since its `ended` event: each is a status entry for a lifetime that is gone. Null while it has not ended.
  function statusAfterEnd(p: Page, lifetime: string): () => number | null {
    const writes = vi.spyOn(p.reactivity.SvelteMap.prototype, "set");
    let endedAt: number | null = null;
    p.copies.onLifetimeChange((event, id) => {
      if (event === "ended" && id === lifetime) endedAt = writes.mock.calls.length;
    });
    return () => (endedAt === null ? null : writes.mock.calls.slice(endedAt).filter(([key]) => key === lifetime).length);
  }

  test("stop at a proof whose store ends the lifetime: no record is written under the name the end gave back, that name is not asked for again, and the ended lifetime's status is written no more", async () => {
    const { p, lifetime } = await owingTwo();
    const owed = { x: spent("x"), u: spent("u"), holderX: manager.holder(lock("x")), holderU: manager.holder(lock("u")) };
    const asked = asksFor(p, "u");
    const afterEnd = statusAfterEnd(p, lifetime);
    atFirstStore(p, lifetime, () => p.copies.endTabLifetime(lifetime));
    settleNames(p, lifetime);
    const ended = {
      x: spent("x").upTo,
      u: spent("u"),
      statusAfterEnd: afterEnd(),
    };
    await settle(p);

    expect({ owed, ended, after: { u: spent("u"), askedU: asksFor(p, "u") - asked, holderU: manager.holder(lock("u")), holderX: manager.holder(lock("x")), lostInCopy: lostInLastCopy() } }).toEqual({
      owed: { x: { upTo: null, writers: [] }, u: { upTo: null, writers: [] }, holderX: "a", holderU: "a" },
      ended: { x: 1, u: { upTo: null, writers: [] }, statusAfterEnd: 0 },
      // The copy the first proof stored still names `u`'s loss: a page that resumes it owes that record.
      after: { u: { upTo: null, writers: [] }, askedU: 0, holderU: null, holderX: null, lostInCopy: ["u"] },
    });
  });

  test("stop at a proof after which a doubt is armed: the next record waits, its name held, for the doubt's end and is proved then", async () => {
    const { p, lifetime } = await owingTwo();
    // The page is shown again from the back/forward cache while the first copy is stored: every name it holds is in doubt until its wake check answers.
    atFirstStore(p, lifetime, () => pageshow(p, true));
    settleNames(p, lifetime);
    const armed = { armed: p.copies.doubtArmed(), x: spent("x").upTo, u: spent("u"), holderU: manager.holder(lock("u")) };
    await settle(p);

    expect({ armed, after: { armed: p.copies.doubtArmed(), u: spent("u"), lostInCopy: lostInLastCopy() } }).toEqual({
      armed: { armed: true, x: 1, u: { upTo: null, writers: [] }, holderU: "a" },
      after: { armed: false, u: { upTo: 1, writers: ["a"] }, lostInCopy: [] },
    });
  });

  test("stop at a proof after which the lock manager fails: no record is written under a name the page can no longer prove, and the tab's copy keeps naming its loss", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const { p, lifetime } = await owingTwo();
    // A request made while the first copy is stored finds the manager broken.
    atFirstStore(p, lifetime, () => {
      p.faults.request = "throw";
      p.copies.leaseAllocator(lifetime).cancel();
    });
    settleNames(p, lifetime);
    const failed = { failed: p.copies.failedMidLife(), x: spent("x").upTo, u: spent("u"), lostInCopy: lostInLastCopy() };
    await settle(p);

    expect({ failed, after: { u: spent("u"), lostInCopy: lostInLastCopy() } }).toEqual({
      failed: { failed: true, x: 1, u: { upTo: null, writers: [] }, lostInCopy: ["u"] },
      after: { u: { upTo: null, writers: [] }, lostInCopy: ["u"] },
    });
  });

  test("let a lifetime end while its request for a name waits: the answer to the withdrawn request writes no status for the ended lifetime", async () => {
    // Another window holds `u`, so the lifetime's request for it waits.
    holdName(manager, "o", lock("u"));
    const { p, lifetime } = await owingTwo();
    const waiting = { queued: manager.waiting(lock("u")), holderU: manager.holder(lock("u")) };
    const afterEnd = statusAfterEnd(p, lifetime);
    // The tab is closed: the layout lets it go and its lifetime ends.
    p.harness.resetLayout([]);
    p.copies.endTabLifetime(lifetime);
    await settle(p);

    expect({ waiting, after: { queued: manager.waiting(lock("u")), holderU: manager.holder(lock("u")), statusAfterEnd: afterEnd() } }).toEqual({
      waiting: { queued: 1, holderU: "o" },
      after: { queued: 0, holderU: "o", statusAfterEnd: 0 },
    });
  });
});
