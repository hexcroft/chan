// @vitest-environment jsdom
//
// A lifetime that ends in its own turn: while the registry acts for one lifetime (telling its listeners its copy was stored, its names were lost or its tab is stranded; taking a step on its tab's hub at a wake check that found its names lost, at the lock manager's failure, at a store of its replica whole or at a resumed claim), a listener it calls closes the tab, and the lifetime ends there. From its end on nothing more is done for it: no later listener hears of it, its status is written no more, no name is asked for it and no step is taken on its hub, while every other lifetime still has its turn.
//
// Each page here is loaded through `openPage` over the one jsdom localStorage and one FakeLockManager. A tab is closed as a tab's close does: the layout lets it go and its lifetime ends. A pumped tab is bound to a hub with no pump (`replicaHost`); a listener of the hub's steps hears each step once it is taken, as a listener of the hub's `changed` sink would.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { copyIdOf, DISK, PATH, queuedCopy, TAB, tabOf } from "../__tests__/pumpedPage";
import { closePages, freeze, holdName, liveReplica, openPage, pagehide, pageshow, plantReplica, replicaHost, resume, settle, type Page } from "../__tests__/recoveryHarness";
import type { Mirror } from "./replica/mirror";
import type { Replica } from "./replica/replica";

let manager: FakeLockManager;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
  vi.useFakeTimers();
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

async function debounce(p: Page): Promise<void> {
  vi.advanceTimersByTime(500);
  await settle(p);
}

/// Closes the tab of `lifetime` as a tab's close does. With `keep`, the layout keeps the tab and only its lifetime ends, as where a fresh lifetime of the same tab takes over.
function closeTab(p: Page, lifetime: string, keep = false): void {
  if (!keep) p.harness.resetLayout(p.tabs.openFileTabs().filter((t) => t.tabLifetimeId !== lifetime));
  p.copies.endTabLifetime(lifetime);
}

interface AfterEnd {
  /// The page's reactive map writes keyed by the lifetime: each a status entry for a lifetime that is gone.
  statusWrites: number;
  /// Names the page asked its lock manager for that it had not asked for before the end.
  freshAsks: number;
  /// What a listener added after the one that closed the tab heard of the lifetime.
  events: string[];
}

/// Records what `lifetime` meets from its `ended` event on (null while it has not ended), through a listener added now.
function watchEnd(p: Page, lifetime: string): () => AfterEnd | null {
  const writes = vi.spyOn(p.reactivity.SvelteMap.prototype, "set");
  let at: { writes: number; asks: number } | null = null;
  const events: string[] = [];
  p.copies.onLifetimeChange((event, id) => {
    if (id !== lifetime) return;
    if (at !== null) events.push(event);
    else if (event === "ended") at = { writes: writes.mock.calls.length, asks: p.locks.requests.length };
  });
  return () => {
    if (at === null) return null;
    const asked = new Set(p.locks.requests.slice(0, at.asks).map((r) => r.name));
    return {
      statusWrites: writes.mock.calls.slice(at.writes).filter(([key]) => key === lifetime).length,
      freshAsks: p.locks.requests.slice(at.asks).filter((r) => !asked.has(r.name)).length,
      events: [...events],
    };
  };
}

describe("a lifetime whose listener closes its tab while the listeners are told of it", () => {
  const IDS = ["a", "b", "c"] as const;
  type Id = (typeof IDS)[number];
  type ById<T> = Record<Id, T>;

  function byId<T>(f: (id: Id) => T): ById<T> {
    return { a: f("a"), b: f("b"), c: f("c") };
  }

  /// Opens tabs `a`, `b` and `c`, each edited away from its saved text, and lets their lifetimes start, take their allocators and store their copies.
  async function threeTabs(p: Page): Promise<ById<string>> {
    const tabs = IDS.map((id) => p.harness.fileTab({ id, path: `notes/${id}.md`, content: `edit ${id}\n`, saved: "saved\n" }));
    p.harness.resetLayout(tabs);
    await settle(p);
    return byId((id) => tabs[IDS.indexOf(id)]!.tabLifetimeId);
  }

  function copyIds(p: Page, lifetime: ById<string>): ById<string | null> {
    return byId((id) => p.copies.copyFieldsOf(lifetime[id]).copyId);
  }

  /// Adds a listener that runs `act` the first time the lifetime `id` is told `event` from now on.
  function onFirst(p: Page, id: string, event: string, act: () => void): void {
    let done = false;
    p.copies.onLifetimeChange((e, lifetime) => {
      if (done || e !== event || lifetime !== id) return;
      done = true;
      act();
    });
  }

  /// Every event each tab's lifetime is told from now on, through a listener added now.
  function hear(p: Page, lifetime: ById<string>): ById<string[]> {
    const heard: ById<string[]> = { a: [], b: [], c: [] };
    p.copies.onLifetimeChange((event, id) => {
      const tab = IDS.find((t) => lifetime[t] === id);
      if (tab !== undefined) heard[tab].push(event);
    });
    return heard;
  }

  /// The status writes and events `a` met after its end.
  function endOf(afterEnd: () => AfterEnd | null): { statusWrites: number; events: string[] } | null {
    const seen = afterEnd();
    return seen === null ? null : { statusWrites: seen.statusWrites, events: seen.events };
  }

  test("told its copy was stored at the doubt's end: the listeners after the one that closed it hear nothing more of it, and the tab after it stores its copy", async () => {
    const p = await openPage(manager, "s");
    const lifetime = await threeTabs(p);
    // The page is frozen, and `a` and `c` are edited under the doubt; their copies wait for its end.
    freeze(p);
    await settle(p);
    p.harness.readTab("a")!.content = "later a\n";
    p.harness.readTab("c")!.content = "later c\n";
    await settle(p);
    onFirst(p, lifetime.a, "stored", () => closeTab(p, lifetime.a));
    const heard = hear(p, lifetime);
    const afterEnd = watchEnd(p, lifetime.a);
    resume(p);
    await settle(p);

    expect({ a: endOf(afterEnd), openA: p.harness.readTab("a") ?? null, storedC: heard.c.includes("stored"), armed: p.copies.doubtArmed() }).toEqual({
      a: { statusWrites: 0, events: [] },
      openA: null,
      storedC: true,
      armed: false,
    });
  });

  test("told its names were lost at a wake check: the listeners after the one that closed it hear of no loss after its end, and the tabs after it are told of theirs and move to fresh allocators", async () => {
    const p = await openPage(manager, "s");
    const lifetime = await threeTabs(p);
    const before = copyIds(p, lifetime);
    // The page sleeps in the back/forward cache, where the browser lets every lock it held go; its wake check reads each of them lost.
    pagehide(p, true);
    manager.releaseAll("s");
    onFirst(p, lifetime.a, "lost", () => closeTab(p, lifetime.a));
    const heard = hear(p, lifetime);
    const afterEnd = watchEnd(p, lifetime.a);
    pageshow(p, true);
    await settle(p);
    const after = copyIds(p, lifetime);

    expect({
      a: endOf(afterEnd),
      openA: p.harness.readTab("a") ?? null,
      lostB: heard.b.includes("lost"),
      lostC: heard.c.includes("lost"),
      movedB: after.b !== null && after.b !== before.b,
      movedC: after.c !== null && after.c !== before.c,
    }).toEqual({
      a: { statusWrites: 0, events: [] },
      openA: null,
      lostB: true,
      lostC: true,
      movedB: true,
      movedC: true,
    });
  });

  test("told its names were lost at a wake check, where the listener ends it and a fresh lifetime of the same tab starts and stores in that turn: the listeners after it hear of no loss the fresh lifetime never had", async () => {
    const p = await openPage(manager, "s");
    const lifetime = await threeTabs(p);
    pagehide(p, true);
    manager.releaseAll("s");
    // The layout keeps `a`: a store asked for now starts a fresh lifetime of the same tab, which writes the tab's copy at once.
    onFirst(p, lifetime.a, "lost", () => {
      closeTab(p, lifetime.a, true);
      p.copies.storeCopyNow(lifetime.a);
    });
    const heard = hear(p, lifetime);
    const afterEnd = watchEnd(p, lifetime.a);
    pageshow(p, true);
    await settle(p);
    const seen = afterEnd();

    expect({
      freshStored: seen?.events[0] ?? null,
      lostAfterEnd: seen?.events.includes("lost") ?? null,
      freshLives: p.copies.copyFieldsOf(lifetime.a).copyId !== null,
      lostB: heard.b.includes("lost"),
      lostC: heard.c.includes("lost"),
    }).toEqual({
      freshStored: "stored",
      lostAfterEnd: false,
      freshLives: true,
      lostB: true,
      lostC: true,
    });
  });

  test("told it is stranded at the lock manager's failure: the listeners after the one that closed it hear nothing more of it, and the tabs after it are stranded", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const p = await openPage(manager, "s");
    const host = replicaHost(p);
    const lifetime = await threeTabs(p);
    // Each tab's replica holds a queued run the server never confirmed, so the failure strands it.
    for (const id of IDS) host.bind(id, p.replica.restoreFromRecovery(queuedCopy(`q${id}`), p.copies.copyFieldsOf(lifetime[id]).copyId!));
    await settle(p);
    onFirst(p, lifetime.a, "stranded", () => closeTab(p, lifetime.a));
    const heard = hear(p, lifetime);
    const afterEnd = watchEnd(p, lifetime.a);
    // A request made now finds the manager broken.
    p.faults.request = "throw";
    p.copies.leaseAllocator(lifetime.a).cancel();
    await settle(p);

    expect({
      failed: p.copies.failedMidLife(),
      a: endOf(afterEnd),
      openA: p.harness.readTab("a") ?? null,
      b: { stranded: heard.b.includes("stranded"), status: p.copies.copyStatus(lifetime.b).stranded },
      c: { stranded: heard.c.includes("stranded"), status: p.copies.copyStatus(lifetime.c).stranded },
    }).toEqual({
      failed: true,
      a: { statusWrites: 0, events: [] },
      openA: null,
      b: { stranded: true, status: true },
      c: { stranded: true, status: true },
    });
  });
});

describe("a lifetime whose tab a listener of its hub closes at a step the registry takes for it", () => {
  type Picks = (before: Replica, after: Replica) => boolean;

  /// Makes a listener of `hub`'s steps close the tab (`close`) at the first step taken from now on that `at` picks, given the replica before and after it. Answers how many steps were taken on the hub after that one, or null while none was picked.
  function closeAtStep(hub: Mirror, at: Picks, close: () => void): () => number | null {
    const take = hub.applyStep.bind(hub);
    let after: number | null = null;
    hub.applyStep = (step) => {
      const before = hub.replica();
      take(step);
      if (after !== null) after += 1;
      else if (at(before, hub.replica())) {
        after = 0;
        close();
      }
    };
    return () => after;
  }

  const numbersHeldInput: Picks = (before, after) => before.heldInput !== null && after.heldInput === null;
  const rekeys: Picks = (before, after) => after.clientId !== before.clientId;
  const distrusts: Picks = (before, after) => after.distrusted.size > before.distrusted.size;
  const marksStored: Picks = (before, after) => after.storedRevision !== before.storedRevision;

  interface Pumped {
    p: Page;
    hub: Mirror;
    /// The allocator the replica numbers under: the lifetime's copy id.
    id: string;
    lifetime: string;
  }

  /// A tab of PATH in window "a" whose text a hub holds, numbering under the lifetime's allocator once its lock is granted, attached and clean. `numbering` stands for the registry's word on whether the hub may number now.
  async function pumped(numbering: () => boolean = () => true): Promise<Pumped> {
    const p = await openPage(manager, "a");
    const host = replicaHost(p);
    p.harness.resetLayout([p.harness.fileTab({ id: TAB, path: PATH, content: DISK, saved: DISK })]);
    await settle(p);
    const lifetime = tabOf(p).tabLifetimeId;
    const id = copyIdOf(p);
    const hub = host.bind(TAB, liveReplica(p, DISK, id), { numbering });
    p.flush();
    return { p, hub, id, lifetime };
  }

  test.each([
    { step: "numbers the input it held", at: numbersHeldInput },
    { step: "moves the replica to a fresh allocator", at: rekeys },
    { step: "distrusts the lost allocator's queued run", at: distrusts },
  ])("at a wake check that found its allocator lost while it held input, the step that $step: no status is written for it, no name is asked for it and no step is taken on its hub after its end", async ({ at }) => {
    let numbering = true;
    const t = await pumped(() => numbering);
    // One edit is numbered, and the next is held unnumbered while the hub may not number.
    t.hub.personWrite(`${DISK}one\n`);
    t.p.flush();
    numbering = false;
    t.hub.personWrite(`${DISK}one\ntwo\n`);
    t.p.flush();
    numbering = true;
    await debounce(t.p);
    const held = t.hub.replica().heldInput !== null;
    // The page sleeps in the back/forward cache, where the browser takes its locks back, and another window takes the allocator.
    pagehide(t.p, true);
    manager.evict("a");
    holdName(manager, "w", lock(t.id));
    const stepsAfter = closeAtStep(t.hub, at, () => closeTab(t.p, t.lifetime));
    const afterEnd = watchEnd(t.p, t.lifetime);
    pageshow(t.p, true);
    await settle(t.p);

    expect({ held, openTab: t.p.harness.readTab(TAB) ?? null, afterEnd: afterEnd(), stepsAfter: stepsAfter() }).toEqual({
      held: true,
      openTab: null,
      afterEnd: { statusWrites: 0, freshAsks: 0, events: [] },
      stepsAfter: 0,
    });
  });

  test("at the lock manager's failure, the step that moves its replica to a private allocator: no status is written for it and no step is taken on its hub after its end", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const t = await pumped();
    const stepsAfter = closeAtStep(t.hub, rekeys, () => closeTab(t.p, t.lifetime));
    const afterEnd = watchEnd(t.p, t.lifetime);
    // A request made now finds the manager broken.
    t.p.faults.request = "throw";
    t.p.copies.leaseAllocator(t.lifetime).cancel();
    await settle(t.p);

    expect({ failed: t.p.copies.failedMidLife(), openTab: t.p.harness.readTab(TAB) ?? null, afterEnd: afterEnd(), stepsAfter: stepsAfter() }).toEqual({
      failed: true,
      openTab: null,
      afterEnd: { statusWrites: 0, freshAsks: 0, events: [] },
      stepsAfter: 0,
    });
  });

  test("at a store of its replica whole, the step that tells the hub its revision is stored: no status is written for it and its listeners are not told of the store after its end", async () => {
    const t = await pumped();
    const stepsAfter = closeAtStep(t.hub, marksStored, () => closeTab(t.p, t.lifetime));
    const afterEnd = watchEnd(t.p, t.lifetime);
    t.hub.personWrite(`${DISK}typed\n`);
    t.p.flush();
    await debounce(t.p);

    expect({ openTab: t.p.harness.readTab(TAB) ?? null, afterEnd: afterEnd(), stepsAfter: stepsAfter() }).toEqual({
      openTab: null,
      afterEnd: { statusWrites: 0, freshAsks: 0, events: [] },
      stepsAfter: 0,
    });
  });

  test("at a resumed claim, the step that distrusts a lost run the claimed copy queued: no status is written for it and the claim's hold is given back", async () => {
    const p = await openPage(manager, "a");
    const host = replicaHost(p);
    p.harness.resetLayout([p.harness.fileTab({ id: TAB, path: PATH, content: DISK, saved: DISK })]);
    await settle(p);
    const lifetime = tabOf(p).tabLifetimeId;
    // Another page load left a copy under `x` whose run `x:1` is queued, and which names `x` as lost: the page that lost it may have sent the run.
    const copy = queuedCopy("x");
    const lineage = [{ id: "x", upTo: 1 }];
    const lost = [{ id: "x", key: null, gen: null }];
    const key = plantReplica({ path: PATH, id: "x", copy, lineage, unverifiedLost: lost });
    const hold = await p.copies.pageLockManager()!.take(lock("x"), {}, { ifAvailable: true });
    const hub = host.bind(TAB, p.replica.restoreFromRecovery(copy, copyIdOf(p), lineage), {}, 2);
    const stepsAfter = closeAtStep(hub, distrusts, () => closeTab(p, lifetime));
    const afterEnd = watchEnd(p, lifetime);
    p.copies.adoptClaimHold(lifetime, "x", hold!, { key, gen: 1, value: localStorage.getItem(key)!, unverifiedLost: lost });
    const ended = afterEnd();
    await settle(p);

    expect({ ended, openTab: p.harness.readTab(TAB) ?? null, afterEnd: afterEnd(), stepsAfter: stepsAfter(), holderX: manager.holder(lock("x")) }).toEqual({
      ended: { statusWrites: 0, freshAsks: 0, events: [] },
      openTab: null,
      afterEnd: { statusWrites: 0, freshAsks: 0, events: [] },
      stepsAfter: 0,
      holderX: null,
    });
  });
});
