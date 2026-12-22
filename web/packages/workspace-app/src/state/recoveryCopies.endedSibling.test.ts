// @vitest-environment jsdom
//
// The registry's walks over every lifetime of the page (the doubt's end, the names a wake check found lost, the lock manager's failure and the tabs that failure strands) tell each lifetime's listeners as they go, and a listener may close a tab then and end its lifetime, another tab's or the one whose turn it is. A lifetime that ended before its turn is passed over, and one that ends during its turn is told nothing more: nothing is written for it after its end, its status included, and its listeners hear nothing more of it, while every lifetime after it still has its turn.
//
// Each page here is loaded through `openPage` over the one jsdom localStorage and one FakeLockManager, with three tabs open in this order: `a`, `b` and `c`. The first time `a`'s copy is stored during the walk, a listener closes `b` (or, where a test says so, `a` itself) as a tab's close does: the layout lets it go and its lifetime ends.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { queuedCopy } from "../__tests__/pumpedPage";
import { closePages, freeze, openPage, pagehide, pageshow, replicaHost, resume, settle, type Page } from "../__tests__/recoveryHarness";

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

/// What the store holds under the key the lifetime's proof names, while that proof names what its tab would store now: the copy's text and whether its key is protected. Null without such a proof.
function storedCopy(p: Page, lifetime: string): { text: unknown; lock: unknown } | null {
  const key = p.copies.copyFieldsOf(lifetime).storageKey;
  const raw = key === null ? null : localStorage.getItem(key);
  if (raw === null) return null;
  const value = JSON.parse(raw) as { text?: unknown; lock?: unknown };
  return { text: value.text, lock: value.lock };
}

interface Watch {
  /// Every event each lifetime's listeners heard from now on.
  heard: ById<string[]>;
  /// The page's reactive map writes keyed by the closed tab's lifetime since its `ended` event (each a status entry for a lifetime that is gone), and the events its listeners heard after it. Null while it has not ended.
  afterEnd(): { statusWrites: number; events: string[] } | null;
}

/// Watches the three lifetimes, and closes `closes` the first time `a`'s copy is stored from now on.
function closeAtFirstStore(p: Page, lifetime: ById<string>, closes: Id = "b"): Watch {
  const writes = vi.spyOn(p.reactivity.SvelteMap.prototype, "set");
  const heard: ById<string[]> = { a: [], b: [], c: [] };
  let endedAt: { writes: number; events: number } | null = null;
  let closed = false;
  p.copies.onLifetimeChange((event, id) => {
    const tab = IDS.find((t) => lifetime[t] === id);
    if (tab === undefined) return;
    heard[tab].push(event);
    if (tab === closes && event === "ended" && endedAt === null) endedAt = { writes: writes.mock.calls.length, events: heard[closes].length };
    if (tab === "a" && event === "stored" && !closed) {
      closed = true;
      p.harness.resetLayout(IDS.filter((t) => t !== closes).map((t) => p.harness.readTab(t)!));
      p.copies.endTabLifetime(lifetime[closes]);
    }
  });
  return {
    heard,
    afterEnd: () => {
      if (endedAt === null) return null;
      return {
        statusWrites: writes.mock.calls.slice(endedAt.writes).filter(([key]) => key === lifetime[closes]).length,
        events: heard[closes].slice(endedAt.events),
      };
    },
  };
}

describe("a walk over the page's lifetimes that reaches a tab closed during the walk", () => {
  test("at the doubt's end: the closed tab's status is written no more, and the tabs before and after it store their copies in normal form", async () => {
    const p = await openPage(manager, "s");
    const lifetime = await threeTabs(p);
    // The page is frozen, and `a` and `c` are edited under the doubt; their copies wait for its end.
    freeze(p);
    await settle(p);
    p.harness.readTab("a")!.content = "later a\n";
    p.harness.readTab("c")!.content = "later c\n";
    await settle(p);
    const frozen = { armed: p.copies.doubtArmed(), a: storedCopy(p, lifetime.a), c: storedCopy(p, lifetime.c) };
    const watch = closeAtFirstStore(p, lifetime);
    resume(p);
    await settle(p);

    expect({ frozen, after: { armed: p.copies.doubtArmed(), b: watch.afterEnd(), openB: p.harness.readTab("b") ?? null, a: storedCopy(p, lifetime.a), c: storedCopy(p, lifetime.c) } }).toEqual({
      frozen: { armed: true, a: null, c: null },
      after: {
        armed: false,
        b: { statusWrites: 0, events: [] },
        openB: null,
        a: { text: "later a\n", lock: true },
        c: { text: "later c\n", lock: true },
      },
    });
  });

  test("at a wake check that found the page's names lost: the closed tab's status is written no more and it is told of no loss, and the tabs before and after it move to fresh allocators", async () => {
    const p = await openPage(manager, "s");
    const lifetime = await threeTabs(p);
    const before = copyIds(p, lifetime);
    // The page sleeps in the back/forward cache, where the browser lets every lock it held go; its wake check reads each of them lost.
    pagehide(p, true);
    manager.releaseAll("s");
    const watch = closeAtFirstStore(p, lifetime);
    pageshow(p, true);
    await settle(p);
    const after = copyIds(p, lifetime);

    expect({
      b: watch.afterEnd(),
      openB: p.harness.readTab("b") ?? null,
      lostA: watch.heard.a.includes("lost"),
      lostC: watch.heard.c.includes("lost"),
      movedA: after.a !== null && after.a !== before.a,
      movedC: after.c !== null && after.c !== before.c,
      a: storedCopy(p, lifetime.a)?.text,
      c: storedCopy(p, lifetime.c)?.text,
    }).toEqual({
      b: { statusWrites: 0, events: [] },
      openB: null,
      lostA: true,
      lostC: true,
      movedA: true,
      movedC: true,
      a: "edit a\n",
      c: "edit c\n",
    });
  });

  test("at a wake check that found the page's names lost, a tab whose own store closes it: it is told of no loss after its end and its status is written no more, and the tabs after it move to fresh allocators", async () => {
    const p = await openPage(manager, "s");
    const lifetime = await threeTabs(p);
    const before = copyIds(p, lifetime);
    // The page sleeps in the back/forward cache, where the browser lets every lock it held go. At the wake, `a` stores its copy under a fresh allocator in its turn, and that store closes `a`.
    pagehide(p, true);
    manager.releaseAll("s");
    const watch = closeAtFirstStore(p, lifetime, "a");
    pageshow(p, true);
    await settle(p);
    const after = copyIds(p, lifetime);

    expect({
      a: watch.afterEnd(),
      openA: p.harness.readTab("a") ?? null,
      lostB: watch.heard.b.includes("lost"),
      lostC: watch.heard.c.includes("lost"),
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

  test("at the lock manager's failure: the closed tab's status is written no more, and the tabs before and after it move to private allocators and store their copies unprotected", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const p = await openPage(manager, "s");
    const lifetime = await threeTabs(p);
    const before = copyIds(p, lifetime);
    const watch = closeAtFirstStore(p, lifetime);
    // A request made now finds the manager broken.
    p.faults.request = "throw";
    p.copies.leaseAllocator(lifetime.a).cancel();
    await settle(p);
    const after = copyIds(p, lifetime);

    expect({
      failed: p.copies.failedMidLife(),
      b: watch.afterEnd(),
      openB: p.harness.readTab("b") ?? null,
      movedA: after.a !== null && after.a !== before.a,
      movedC: after.c !== null && after.c !== before.c,
      a: storedCopy(p, lifetime.a),
      c: storedCopy(p, lifetime.c),
    }).toEqual({
      failed: true,
      b: { statusWrites: 0, events: [] },
      openB: null,
      movedA: true,
      movedC: true,
      a: { text: "edit a\n", lock: false },
      c: { text: "edit c\n", lock: false },
    });
  });

  test("at the lock manager's failure that strands pumped tabs: the closed tab is not told it is stranded, and the tabs before and after it are", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const p = await openPage(manager, "s");
    const host = replicaHost(p);
    const lifetime = await threeTabs(p);
    // Each tab's replica holds a queued run the server never confirmed, so the failure strands it.
    for (const id of IDS) host.bind(id, p.replica.restoreFromRecovery(queuedCopy(`q${id}`), p.copies.copyFieldsOf(lifetime[id]).copyId!));
    await settle(p);
    const watch = closeAtFirstStore(p, lifetime);
    p.faults.request = "throw";
    p.copies.leaseAllocator(lifetime.a).cancel();
    await settle(p);

    expect({
      failed: p.copies.failedMidLife(),
      b: watch.afterEnd(),
      openB: p.harness.readTab("b") ?? null,
      a: { stranded: watch.heard.a.includes("stranded"), status: p.copies.copyStatus(lifetime.a).stranded },
      c: { stranded: watch.heard.c.includes("stranded"), status: p.copies.copyStatus(lifetime.c).stranded },
    }).toEqual({
      failed: true,
      b: { statusWrites: 0, events: [] },
      openB: null,
      a: { stranded: true, status: true },
      c: { stranded: true, status: true },
    });
  });
});
