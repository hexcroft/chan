// @vitest-environment jsdom
//
// The recovery-copy registry's wake check for a pumped tab across a back/forward cache round trip, as WebKit answers it: after `pageshow` with `persisted: true` the page's `navigator.locks.query()` lists nothing, held or pending, whether or not the page still holds its locks. The check decides by `ifAvailable` probes alone, the page's own lock first: a page that still holds its locks keeps its allocator, and one whose locks the browser let go reads every name it held lost, though another window's hold of a name refuses that name's probe as the page's own hold would. A manager that fails to answer a query leaves the check to its probes.
//
// Each page is loaded through `openPage` over the one jsdom localStorage and one FakeLockManager, with fake timers for the 500 ms debounce.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import {
  closePages,
  copyPath,
  holdName,
  liveReplica,
  openPage,
  pagehide,
  pageshow,
  pushHead,
  replicaHost,
  settle,
  stored,
  watchStorage,
  type Page,
  type StorageWatch,
} from "../__tests__/recoveryHarness";
import { copyKey } from "./recoveryCodec";
import type { Mirror } from "./replica/mirror";
import type { FileTab } from "./tabs.svelte";

const PATH = "notes/a.md";
const SAVED = "saved\n";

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

function tab(p: Page): FileTab {
  const t = p.harness.readTab("t1");
  if (!t) throw new Error("no tab t1");
  return t;
}

function keyOf(id: string): string {
  return copyKey(copyPath(PATH), id, null);
}

interface Pumped {
  p: Page;
  hub: Mirror;
  id: string;
  lifetime: string;
}

/// A pumped tab of PATH in window "a" whose first number is queued, sent and stored whole under its allocator's protected key.
async function queuedAndStored(): Promise<Pumped> {
  const p = await openPage(manager, "a");
  const host = replicaHost(p);
  p.harness.resetLayout([p.harness.fileTab({ id: "t1", path: PATH, content: SAVED, saved: SAVED })]);
  p.flush();
  await settle(p);
  const lifetime = tab(p).tabLifetimeId;
  const id = p.copies.copyFieldsOf(lifetime).copyId!;
  const hub = host.bind("t1", liveReplica(p, SAVED, id), {});
  p.flush();
  const t = { p, hub, id, lifetime };
  type(t, "saved\none\n");
  pushHead(p, hub);
  vi.advanceTimersByTime(500);
  await settle(p);
  return t;
}

function type(t: Pumped, text: string): void {
  t.hub.personWrite(text);
  t.p.flush();
}

/// Where the tab stands after a wake: who holds its allocator's lock, whether the page still counts it as its own, and what its replica carries.
function woken(t: Pumped) {
  const r = t.hub.replica();
  return {
    holder: manager.holder(lock(t.id)),
    owns: t.p.copies.ownsName(t.lifetime, t.id),
    movedOff: t.p.copies.copyFieldsOf(t.lifetime).copyId !== t.id,
    rekeyed: r.clientId !== t.id,
    distrusted: [...r.distrusted].includes(t.id),
    armed: t.p.copies.doubtArmed(),
    lockFree: t.p.copies.lockFree(),
    failedMidLife: t.p.copies.failedMidLife(),
  };
}

describe("a pumped tab's wake check, whose snapshot lists nothing", () => {
  test("when the browser let every lock of the cached page go and another window took the copy id, the id reads lost: the tab moves to a fresh allocator and its next store writes nothing under the other window's lock", async () => {
    const t = await queuedAndStored();
    const events: string[] = [];
    t.p.copies.onLifetimeChange((event) => events.push(event));

    pagehide(t.p, true);
    manager.hideFromQuery("a");
    manager.releaseAll("a");
    holdName(manager, "w", lock(t.id));
    pageshow(t.p, true);
    await settle(t.p);
    const after = { ...woken(t), numbering: t.p.copies.numberingAllowed(t.lifetime), lostEvents: events.filter((e) => e === "lost").length };
    const mark = watch.ops.length;
    type(t, "saved\none\nafter the wake\n");
    t.p.copies.storeCopyNow(t.lifetime);
    const underOthersLock = watch.ops.slice(mark).filter((o) => o.op === "set" && o.key === keyOf(t.id)).map((o) => o.holder);

    expect({ after, underOthersLock }).toEqual({
      after: { holder: "w", owns: false, movedOff: true, rekeyed: true, distrusted: true, armed: false, lockFree: false, failedMidLife: false, numbering: true, lostEvents: 1 },
      underOthersLock: [],
    });
  });

  test("when the page still holds its locks, the tab keeps its allocator, its key and its lock", async () => {
    const t = await queuedAndStored();
    const events: string[] = [];
    t.p.copies.onLifetimeChange((event) => events.push(event));

    pagehide(t.p, true);
    manager.hideFromQuery("a");
    pageshow(t.p, true);
    await settle(t.p);

    expect({ after: woken(t), numbering: t.p.copies.numberingAllowed(t.lifetime), stored: stored(keyOf(t.id))?.kind, lost: events.filter((e) => e === "lost" || e === "lock-failed").length }).toEqual({
      after: { holder: "a", owns: true, movedOff: false, rekeyed: false, distrusted: false, armed: false, lockFree: false, failedMidLife: false },
      numbering: true,
      stored: "replica",
      lost: 0,
    });
  });

  test("a wake whose lock query is refused fails nothing: the doubt ends by the probes and the tab keeps its allocator and its lock", async () => {
    const t = await queuedAndStored();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});

    t.p.faults.query = "reject";
    pagehide(t.p, true);
    manager.hideFromQuery("a");
    pageshow(t.p, true);
    await settle(t.p);

    expect({ after: woken(t), numbering: t.p.copies.numberingAllowed(t.lifetime), warned: warn.mock.calls.length }).toEqual({
      after: { holder: "a", owns: true, movedOff: false, rekeyed: false, distrusted: false, armed: false, lockFree: false, failedMidLife: false },
      numbering: true,
      warned: 0,
    });
  });
});
