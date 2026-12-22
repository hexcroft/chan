// @vitest-environment jsdom
//
// A reload the person chose over a pumped tab's unconfirmed edits, where the tab's lifetime had moved to a fresh allocator its replica never took. At the last number the pump asks for a fresh allocator before it replaces a run, and the replica stays on the allocator before for as long as the run's record or the store is refused: the lifetime's copy id is then the fresh allocator, and the run the reload throws away is under the one before. That run's copy is removed, or its record owed and proved, under the id it was numbered under, so no copy of it is left that a later page could resume; the copies written under the fresh allocator meanwhile hold the thrown-away text and go too.
//
// The pumped pages here are loaded through `openPage` with replica sync on, over the one jsdom localStorage and one FakeLockManager: the real tab, registry, offers and pump, with the server's part played on the page's document sockets. The last test binds a hub with no pump to the registry and commits a load's lease itself.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { copyIdOf, DISK, fileAnswer, hubOf, PATH, queueOf, TAB } from "../__tests__/pumpedPage";
import {
  closePages,
  copyPath,
  liveReplica,
  openPage,
  pagehide,
  pageshow,
  recoveryKeys,
  replicaHost,
  settle,
  SPENT,
  stored,
  watchStorage,
  type Page,
  type ReplicaHost,
  type StorageWatch,
} from "../__tests__/recoveryHarness";
import { L1 } from "../__tests__/replicaPump";
import { copyKey, parseCopyKey } from "./recoveryCodec";
import type { Mirror } from "./replica/mirror";
import { MAX_SEQ, type Replica } from "./replica/replica";

/// The last two numbers an allocator can give.
const LAST = MAX_SEQ - 1;
const BEFORE_LAST = MAX_SEQ - 2;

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

/// The protected key of `id` at PATH.
function keyOf(id: string): string {
  return copyKey(copyPath(PATH), id, null);
}

function quota(): DOMException {
  return new DOMException("the store is full", "QuotaExceededError");
}

function spentUpTo(id: string): number | null {
  const raw = localStorage.getItem(SPENT + id);
  return raw === null ? null : (JSON.parse(raw) as { upTo: number }).upTo;
}

/// The stored whole-replica copies a later page could still resume a run from: each one no other stored copy names as superseded, with the queued numbers no spent record covers, by the id its key names.
function resumable(names: Record<string, string>): Array<{ id: string; unspent: number[] }> {
  const keys = recoveryKeys();
  const superseded = new Set(keys.flatMap((k) => ((stored(k)?.preds as Array<{ key: string }> | undefined) ?? []).map((x) => x.key)));
  const out: Array<{ id: string; unspent: number[] }> = [];
  for (const key of keys) {
    const copy = stored(key)?.copy as { queue: Array<{ client: string; seq: number }> } | undefined;
    if (copy === undefined || superseded.has(key)) continue;
    const unspent = copy.queue.filter((u) => u.seq > (spentUpTo(u.client) ?? 0)).map((u) => u.seq);
    const id = parseCopyKey(key)!.id;
    if (unspent.length > 0) out.push({ id: names[id] ?? id, unspent });
  }
  return out;
}

/// `r` with every number below `next` given out under its allocator and landed: a page that has numbered that many edits.
function numbered(r: Replica, next: number): Replica {
  const held = new Map(r.held);
  held.set(r.clientId, { minted: next - 1, sentUpTo: next - 1, landedUpTo: next - 1, landedEpoch: L1, inherited: false });
  return { ...r, nextSeq: next, held };
}

async function typeText(p: Page, text: string): Promise<void> {
  const tab = p.harness.readTab(TAB)!;
  expect(p.tabs.setTabContentByPerson(tab, text)).toBe("applied");
  await settle(p);
}

interface Rotated {
  p: Page;
  /// The allocator the tab's replica numbers under, and the run was queued under.
  first: string;
  /// The fresh allocator the lifetime moved to, which the replica never took.
  second: string;
  names: Record<string, string>;
  /// Lets the grant of the fresh allocator reach the page.
  grant(): void;
  /// What stood once the server had stopped the tab: the allocator the replica numbers under, the run it had queued before the stop and holds retired and unproved after it, the stored copies by the id each is under, and the run's record.
  stopped: {
    numbersUnder: string;
    queued: string[];
    unproved: string[];
    copies: Array<{ id: string; kind: unknown; namesFirst: boolean }>;
    record: number | null;
    stop: unknown;
  };
}

/// Window "b" with a pumped tab of PATH whose file takes 10 bytes of text. Its replica holds two unsent edits under its allocator's last two numbers, the first over the budget and the second back under it, stored whole under that allocator; storage refuses to remove that copy from here on. Once the socket is live the pump asks for a fresh allocator to replace the run under, whose grant is held back, and storage refuses the run's record while `refusing.on` holds: the lifetime is on the fresh allocator, the replica on the one before. The server then stops the tab.
async function rotatedThenStopped(refusing: { on: boolean }): Promise<Rotated> {
  const p = await openPage(manager, "b", { sync: true });
  p.harness.resetLayout([p.harness.fileTab({ id: TAB, path: PATH, content: "", saved: "", savedMtime: null, savedMtimeNs: null, loading: true, mode: "source" })]);
  await settle(p);
  vi.spyOn(p.client.api, "readStream").mockResolvedValue({ ...fileAnswer(DISK), max_editable_bytes: 10 });
  await p.tabs.reloadTabFromDisk(TAB);
  await settle(p);
  const first = copyIdOf(p);
  const hub = hubOf(p);
  hub.applyStep({ replica: numbered(hub.replica(), BEFORE_LAST), viewChange: null, outcome: "seeded" });
  await settle(p);
  await typeText(p, `${DISK}world!\n`);
  await typeText(p, `${DISK}ab\n`);
  await vi.advanceTimersByTimeAsync(600);
  await settle(p);
  watch.removeFault = (key) => key === keyOf(first);
  watch.writeFault = (key) => (key === SPENT + first && refusing.on ? quota() : undefined);
  let grant = (): void => {};
  p.faults.late = { names: (name) => name.startsWith("chan:copy:"), until: new Promise<void>((resolve) => (grant = resolve)) };
  p.sync!.goLive(p.sync!.lastDocSocket());
  await settle(p);
  p.faults.late = null;
  const second = copyIdOf(p);
  const names = { [first]: "F1", [second]: "F2" };
  const queued = queueOf(p, names);
  p.sync!.lastDocSocket().deliver({ type: "moved" });
  await settle(p);
  const r = hubOf(p).replica();
  const copies = recoveryKeys().map((k) => ({
    id: names[parseCopyKey(k)!.id] ?? "other",
    kind: stored(k)?.kind,
    namesFirst: ((stored(k)?.preds as Array<{ key: string }>) ?? []).some((x) => x.key === keyOf(first)),
  })).sort((a, b) => a.id.localeCompare(b.id));
  return {
    p, first, second, names, grant: () => grant(),
    stopped: {
      numbersUnder: names[r.clientId] ?? "other", queued, unproved: p.replica.unprovedRetirements(r).map((x) => `${names[x.id] ?? x.id}:${x.upTo}`),
      copies, record: spentUpTo(first), stop: p.tabDocs.replicaReading(TAB)?.stop,
    },
  };
}

/// Reload from disk, answered yes, over "disk\n".
async function reloadFromDisk(p: Page): Promise<void> {
  vi.spyOn(p.client.api, "readStream").mockResolvedValue({ ...fileAnswer("disk\n"), authority_version: 2 });
  const reloading = p.tabs.forceReloadFromDisk(TAB);
  await settle(p);
  if (p.confirm.confirmState.open) p.confirm.resolveConfirm(true);
  await reloading;
  await settle(p);
}

const STOPPED = {
  numbersUnder: "F1",
  queued: [`F1:${BEFORE_LAST}`, `F1:${LAST}`],
  unproved: [`F1:${LAST}`],
  // The copy written under the fresh allocator is the only one that names the run's copy as superseded.
  copies: [{ id: "F1", kind: "replica", namesFirst: false }, { id: "F2", kind: "text", namesFirst: true }],
  record: null,
  stop: "moved",
};

describe("Reload from disk over a run queued under the allocator before the lifetime's", () => {
  test("proves that run spent under its own id where its copy cannot be removed, so no copy of it is left to resume", async () => {
    const refusing = { on: true };
    const t = await rotatedThenStopped(refusing);
    // Storage takes the record again from here on.
    refusing.on = false;
    await reloadFromDisk(t.p);
    const reloaded = { text: hubOf(t.p).text(), queue: queueOf(t.p, t.names), fresh: ![t.first, t.second].includes(copyIdOf(t.p)) };
    t.grant();
    await vi.advanceTimersByTimeAsync(31_000);
    await settle(t.p);
    const writers = watch.ops.filter((o) => o.op === "set" && o.key === SPENT + t.first).map((o) => o.holder);

    expect({ stopped: t.stopped, reloaded, after: { record: spentUpTo(t.first), writers, resumable: resumable(t.names), secondHolder: manager.holder(lock(t.second)) } }).toEqual({
      stopped: STOPPED,
      reloaded: { text: "disk\n", queue: [], fresh: true },
      after: { record: LAST, writers: ["b"], resumable: [], secondHolder: null },
    });
  });

  test("owes the record storage still refuses at the reload, keeps the run's id for it, and proves it at the next try", async () => {
    const refusing = { on: true };
    const t = await rotatedThenStopped(refusing);
    await reloadFromDisk(t.p);
    const owed = { record: spentUpTo(t.first), kept: stored(keyOf(t.first))?.kind, holder: manager.holder(lock(t.first)) };
    refusing.on = false;
    await vi.advanceTimersByTimeAsync(31_000);
    await settle(t.p);

    expect({ stopped: t.stopped, owed, after: { record: spentUpTo(t.first), resumable: resumable(t.names) } }).toEqual({
      stopped: STOPPED,
      owed: { record: null, kept: "replica", holder: "b" },
      after: { record: LAST, resumable: [] },
    });
  });
});

describe("a load's commit that names a run under the allocator before the lifetime's", () => {
  interface Moved {
    p: Page;
    host: ReplicaHost;
    hub: Mirror;
    lifetime: string;
    first: string;
    second: string;
    /// What stood once the lifetime had moved: its copy id, the allocator its replica numbers under, and the copy under the fresh allocator.
    moved: { copyId: boolean; numbersUnder: boolean; second: unknown; namesFirst: boolean };
  }

  /// A tab of PATH in window "a" whose hub, with no pump, numbers under the lifetime's allocator and holds one unsent edit, stored whole. The lifetime then moves to a fresh allocator, as its pump asks at the last number, and the replica stays on the one before. Storage refuses to remove the run's copy while `keeping.on` holds.
  async function movedOff(keeping: { on: boolean }): Promise<Moved> {
    const p = await openPage(manager, "a");
    const host = replicaHost(p);
    p.harness.resetLayout([p.harness.fileTab({ id: "t1", path: PATH, content: "saved\n", saved: "saved\n" })]);
    await settle(p);
    const lifetime = p.harness.readTab("t1")!.tabLifetimeId;
    const first = p.copies.copyFieldsOf(lifetime).copyId!;
    const hub = host.bind("t1", liveReplica(p, "saved\n", first));
    hub.personWrite("saved\none\n");
    await settle(p);
    vi.advanceTimersByTime(500);
    await settle(p);
    watch.removeFault = (key) => key === keyOf(first) && keeping.on;
    const second = p.copies.freshAllocator(lifetime)!;
    await settle(p);
    const moved = {
      copyId: p.copies.copyFieldsOf(lifetime).copyId === second,
      numbersUnder: hub.replica().clientId === first,
      second: stored(keyOf(second))?.kind,
      namesFirst: ((stored(keyOf(second))?.preds as Array<{ key: string }>) ?? []).some((x) => x.key === keyOf(first)),
    };
    return { p, host, hub, lifetime, first, second, moved };
  }

  /// Leases an allocator for a load of "disk\n" and lets its lock land. The step it answers installs a fresh replica under that allocator and commits the lease, as a reload the person chose does, naming the run it threw away under `id`; it runs in the caller's turn, so what the commit did can be read before any effect of the page runs.
  async function leased(t: Moved): Promise<(id: string) => void> {
    const lease = t.p.copies.leaseAllocator(t.lifetime);
    await settle(t.p);
    return (id) => {
      t.host.bind("t1", liveReplica(t.p, "disk\n", lease.id), {}, 2);
      t.p.tabs.setTabContent(t.p.harness.readTab("t1")!, "disk\n");
      lease.commit({ id, upTo: 1 });
    };
  }

  const MOVED = { copyId: true, numbersUnder: true, second: "text", namesFirst: true };

  test("removes the run's copy and the copies written under the lifetime's allocator in that step, before the clean tab settles", async () => {
    const keeping = { on: true };
    const t = await movedOff(keeping);
    keeping.on = false;
    const reload = await leased(t);
    reload(t.first);

    expect({ moved: t.moved, committed: { first: localStorage.getItem(keyOf(t.first)), second: localStorage.getItem(keyOf(t.second)), record: spentUpTo(t.first) } }).toEqual({
      moved: MOVED,
      committed: { first: null, second: null, record: null },
    });
  });

  test("committed under an armed doubt, removes neither copy until the doubt ends, and then proves the record of the run whose copy stays", async () => {
    const t = await movedOff({ on: true });
    pagehide(t.p, true);
    const reload = await leased(t);
    reload(t.first);
    const inDoubt = { armed: t.p.copies.doubtArmed(), first: localStorage.getItem(keyOf(t.first)) !== null, second: localStorage.getItem(keyOf(t.second)) !== null, record: spentUpTo(t.first) };
    pageshow(t.p, true);
    await settle(t.p);

    expect({ moved: t.moved, inDoubt, after: { armed: t.p.copies.doubtArmed(), first: localStorage.getItem(keyOf(t.first)) !== null, second: localStorage.getItem(keyOf(t.second)) !== null, record: spentUpTo(t.first) } }).toEqual({
      moved: MOVED,
      inDoubt: { armed: true, first: true, second: true, record: null },
      after: { armed: false, first: true, second: false, record: 1 },
    });
  });

  test("owes the record of a run whose allocator the page lost and took again for it, and gives the name back once it is proved", async () => {
    const t = await movedOff({ on: true });
    // The page sleeps in the back/forward cache, where the browser takes its locks back, and wakes while storage refuses the run's record: the name is taken again for it, and kept.
    const refusing = { on: true };
    watch.writeFault = (key) => (key === SPENT + t.first && refusing.on ? quota() : undefined);
    pagehide(t.p, true);
    manager.evict("a");
    pageshow(t.p, true);
    await settle(t.p);
    const woken = { numbersUnder: t.hub.replica().clientId === t.first, holder: manager.holder(lock(t.first)), owns: t.p.copies.ownsName(t.lifetime, t.first), record: spentUpTo(t.first) };
    (await leased(t))(t.first);
    await settle(t.p);
    const owed = { record: spentUpTo(t.first), holder: manager.holder(lock(t.first)) };
    refusing.on = false;
    await vi.advanceTimersByTimeAsync(31_000);
    await settle(t.p);

    expect({ moved: t.moved, woken, owed, after: { record: spentUpTo(t.first), holder: manager.holder(lock(t.first)) } }).toEqual({
      moved: MOVED,
      woken: { numbersUnder: true, holder: "a", owns: true, record: null },
      owed: { record: null, holder: "a" },
      after: { record: 1, holder: null },
    });
  });
});
