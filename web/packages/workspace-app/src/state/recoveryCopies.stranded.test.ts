// @vitest-environment jsdom
//
// The registry when the lock manager fails in the middle of a pumped tab's life. The page can no longer prove any id it held a lock for, so a tab with work under such an id (a queued run, held input, a retirement to prove) is stranded: nothing more is numbered under that id, the page no longer owns it, its text is stored unprotected in the same turn, the lifetime's listeners are told once every listener has heard of the failure, and the tab reads suspended, which offers its way on: its text kept as a copy of its own, then a load under a private allocator. A tab with nothing left to settle moves to a private allocator at once and keeps numbering.
//
// Each tab here is bound to a hub made with the page's own mirror module, with no pump, which asks the registry whether it may number, as the tab layer's hubs do; whatever answers a stranded lifetime finds no pump to act for and leaves the tab as the registry left it. Each page is loaded through `openPage` over the one jsdom localStorage and one FakeLockManager, with fake timers for the 500 ms debounce.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import {
  closePages,
  focus,
  liveReplica,
  openPage,
  pagehide,
  pageshow,
  recoveryKeys,
  replicaHost,
  settle,
  stored,
  type Page,
  type ReplicaHost,
} from "../__tests__/recoveryHarness";
import type { Mirror } from "./replica/mirror";
import type { FileTab } from "./tabs.svelte";

const PATH = "notes/a.md";
const SAVED = "saved\n";
const EDITED = "saved\none\n";

let manager: FakeLockManager;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
  vi.useFakeTimers();
  vi.spyOn(console, "warn").mockImplementation(() => {});
});

afterEach(() => {
  closePages();
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

interface Pumped {
  p: Page;
  host: ReplicaHost;
  hub: Mirror;
  /// The allocator the replica numbers under as the test starts.
  first: string;
  lifetime: string;
  /// What the lifetime's listeners heard of the failure, in order.
  events: string[];
}

function tab(p: Page): FileTab {
  const t = p.harness.readTab("t1");
  if (!t) throw new Error("no tab t1");
  return t;
}

/// A tab of PATH in window "a" whose text a hub holds, numbering under the lifetime's allocator, attached and clean.
async function pumped(): Promise<Pumped> {
  const p = await openPage(manager, "a");
  const host = replicaHost(p);
  p.harness.resetLayout([p.harness.fileTab({ id: "t1", path: PATH, content: SAVED, saved: SAVED })]);
  p.flush();
  await settle(p);
  const lifetime = tab(p).tabLifetimeId;
  const first = p.copies.copyFieldsOf(lifetime).copyId!;
  const hub = host.bind("t1", liveReplica(p, SAVED, first), { numbering: () => p.copies.numberingAllowed(lifetime) });
  p.flush();
  const events: string[] = [];
  p.copies.onLifetimeChange((event) => {
    if (event === "lock-failed" || event === "stranded") events.push(event);
  });
  return { p, host, hub, first, lifetime, events };
}

function type(t: Pumped, text: string): void {
  t.hub.personWrite(text);
  t.p.flush();
}

async function debounce(p: Page): Promise<void> {
  vi.advanceTimersByTime(500);
  await settle(p);
}

/// The page's lock manager throws at its next request, which the wake check a focus runs makes. No timer runs.
async function failManager(p: Page): Promise<void> {
  p.faults.request = "throw";
  focus(p);
  await settle(p);
}

function queue(t: Pumped, names: Record<string, string>): string[] {
  return t.p.replica.queueOf(t.hub.replica()).map((u) => `${names[u.client] ?? u.client}:${u.seq}`);
}

/// The stored text copies that hold `text`, as their key form and lineage.
function textCopies(text: string, names: Record<string, string>): Array<{ lock: unknown; lineage: string[] }> {
  return recoveryKeys().map((k) => stored(k)).filter((v) => v?.kind === "text" && v.text === text).map((v) => ({
    lock: v!.lock,
    lineage: (v!.lineage as Array<{ id: string; upTo: number }>).map((e) => `${names[e.id] ?? e.id}:${e.upTo}`),
  }));
}

describe("a lock manager that fails while a pumped tab holds unconfirmed work", () => {
  test("strands the tab: its id is no longer the page's, its text is stored unprotected at once, it reads suspended, and what is typed after is held unnumbered", async () => {
    const t = await pumped();
    type(t, EDITED);
    await debounce(t.p);
    const names = { [t.first]: "F1" };
    await failManager(t.p);
    const failed = {
      failedMidLife: t.p.copies.failedMidLife(), events: [...t.events], sameClient: t.hub.replica().clientId === t.first,
      numbering: t.p.copies.numberingAllowed(t.lifetime), owns: t.p.copies.ownsName(t.lifetime, t.first),
      suspended: t.p.copies.copyStatus(t.lifetime).suspended, stranded: t.p.copies.copyStatus(t.lifetime).stranded, stored: t.p.copies.copyStatus(t.lifetime).stored,
      // Stored in the turn of the failure, before any timer runs: the protected copy is no longer this page's to stand on.
      copies: textCopies(EDITED, names),
    };
    type(t, `${EDITED}two\n`);
    const r = t.hub.replica();
    const typed = { queue: queue(t, names), held: r.heldInput !== null, nextSeq: r.nextSeq, text: t.hub.text() };
    await debounce(t.p);

    expect({ failed, typed, copies: textCopies(`${EDITED}two\n`, names) }).toEqual({
      failed: {
        failedMidLife: true, events: ["lock-failed", "stranded"], sameClient: true, numbering: false, owns: false, suspended: true, stranded: true, stored: true,
        copies: [{ lock: false, lineage: ["F1:1"] }],
      },
      typed: { queue: ["F1:1"], held: true, nextSeq: 2, text: `${EDITED}two\n` },
      copies: [{ lock: false, lineage: ["F1:2"] }],
    });
  });

  test("strands a tab that holds only unnumbered input, or only a retirement it has not proved, as it does one with a queued run", async () => {
    // Input typed while the page sleeps in doubt is held unnumbered; the manager then fails at the wake check.
    const held = await pumped();
    pagehide(held.p, true);
    type(held, `H${SAVED}`);
    const asleep = { held: held.hub.replica().heldInput !== null, queue: queue(held, {}) };
    held.p.faults.request = "throw";
    pageshow(held.p, true);
    await settle(held.p);
    const heldInput = { asleep, events: [...held.events], sameClient: held.hub.replica().clientId === held.first, held: held.hub.replica().heldInput !== null };
    closePages();

    const retired = await pumped();
    retired.hub.applyStep({ replica: { ...retired.hub.replica(), retired: new Map([["z", 2]]) }, viewChange: null, outcome: "retired" });
    await failManager(retired.p);

    expect({
      heldInput,
      retirement: { events: retired.events, sameClient: retired.hub.replica().clientId === retired.first, unproved: retired.p.replica.unprovedRetirements(retired.hub.replica()) },
    }).toEqual({
      heldInput: { asleep: { held: true, queue: [] }, events: ["lock-failed", "stranded"], sameClient: true, held: true },
      retirement: { events: ["lock-failed", "stranded"], sameClient: true, unproved: [{ id: "z", upTo: 2 }] },
    });
  });

  test("leaves the way on open: the text kept as a copy of its own with the whole lineage, then a load under a private allocator that numbers again", async () => {
    const t = await pumped();
    type(t, EDITED);
    await debounce(t.p);
    await failManager(t.p);
    const before = new Set(recoveryKeys());
    const kept = t.p.copies.keepTextAsCopy(t.lifetime);
    const escaped = {
      kept, numbering: t.p.copies.numberingAllowed(t.lifetime),
      copies: recoveryKeys().filter((k) => !before.has(k)).map((k) => stored(k)).map((v) => ({ kind: v!.kind, text: v!.text, lock: v!.lock, lineage: v!.lineage })),
    };
    // The load a kept copy leads to: a fresh replica under an allocator leased for it, committed as it installs.
    const lease = t.p.copies.leaseAllocator(t.lifetime);
    const hub = t.host.bind("t1", liveReplica(t.p, SAVED, lease.id), { numbering: () => t.p.copies.numberingAllowed(t.lifetime) }, 2);
    t.p.tabs.setTabContent(tab(t.p), SAVED);
    lease.commit(null);
    t.p.flush();
    hub.personWrite(`${SAVED}again\n`);

    expect({
      escaped,
      reloaded: {
        fresh: lease.id !== t.first, numbering: t.p.copies.numberingAllowed(t.lifetime), owns: t.p.copies.ownsName(t.lifetime, lease.id),
        suspended: t.p.copies.copyStatus(t.lifetime).suspended, stranded: t.p.copies.copyStatus(t.lifetime).stranded,
        queue: t.p.replica.queueOf(hub.replica()).map((u) => [u.client === lease.id, u.seq]),
      },
    }).toEqual({
      escaped: { kept: "kept", numbering: false, copies: [{ kind: "text", text: EDITED, lock: false, lineage: [{ id: t.first, upTo: 1 }] }] },
      reloaded: { fresh: true, numbering: true, owns: true, suspended: false, stranded: false, queue: [[true, 1]] },
    });
  });
});

describe("a lock manager that fails while a pumped tab has nothing left to settle", () => {
  test("moves the tab's replica to a private allocator with no one told it is stranded: it numbers under that id", async () => {
    const t = await pumped();
    await failManager(t.p);
    const second = t.p.copies.copyFieldsOf(t.lifetime).copyId!;
    const names = { [t.first]: "F1", [second]: "F2" };
    const moved = {
      events: [...t.events], fresh: second !== t.first, client: names[t.hub.replica().clientId], numbering: t.p.copies.numberingAllowed(t.lifetime),
      owns: t.p.copies.ownsName(t.lifetime, second), suspended: t.p.copies.copyStatus(t.lifetime).suspended, stranded: t.p.copies.copyStatus(t.lifetime).stranded,
    };
    type(t, EDITED);

    expect({ moved, queue: queue(t, names), held: t.hub.replica().heldInput !== null }).toEqual({
      moved: { events: ["lock-failed"], fresh: true, client: "F2", numbering: true, owns: true, suspended: false, stranded: false },
      queue: ["F2:1"],
      held: false,
    });
  });
});
