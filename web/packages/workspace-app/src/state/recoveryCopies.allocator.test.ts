// @vitest-environment jsdom
//
// The registry's allocators: a fresh one leased for each load of a tab and committed once the load installs, one minted in the middle of a load, and the allocators a lifetime moves off. A lease asks for its lock at once and changes nothing until its load commits it; a commit keeps the lifetime's history and retires the allocator before it with its hold, which keeps the right to remove the copy that allocator protected until a later write superseded it, and is then let go. A take still waiting when its allocator is replaced is withdrawn, so a close's discard never finds a key no hold of this page may remove. A load that threw away what its allocator had not confirmed proves that allocator's numbers spent when its copy cannot be removed. A retired allocator the page loses leaves its copy to its new holder.
//
// Each page is loaded through `openPage` over the one jsdom localStorage and one FakeLockManager, with fake timers for the 500 ms debounce.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import {
  closePages,
  copyPath,
  focus,
  openPage,
  pagehide,
  pageshow,
  recoveryKeys,
  settle,
  SPENT,
  stored,
  watchStorage,
  type Page,
  type StorageWatch,
} from "../__tests__/recoveryHarness";
import { copyPathPrefix, parseCopyKey } from "./recoveryCodec";
import type { FileTab } from "./tabs.svelte";

const PATH = "notes/a.md";
const SAVED = "saved\n";
const PREFIX = copyPathPrefix(copyPath(PATH));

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

function tab(p: Page, id = "t1"): FileTab {
  const t = p.harness.readTab(id);
  if (!t) throw new Error(`no tab ${id}`);
  return t;
}

function life(p: Page, id = "t1"): string {
  return tab(p, id).tabLifetimeId;
}

function copyId(p: Page, id = "t1"): string {
  return p.copies.copyFieldsOf(life(p, id)).copyId!;
}

/// The person's edit of the tab's whole text.
function type(p: Page, text: string, id = "t1"): void {
  p.tabs.setTabContentByPerson(tab(p, id), text);
  p.flush();
}

/// The one key of PATH whose copy holds `text`.
function keyHolding(text: string): string {
  const found = recoveryKeys().filter((k) => k.startsWith(PREFIX) && stored(k)?.text === text);
  if (found.length !== 1) throw new Error(`${found.length} keys hold ${JSON.stringify(text)}`);
  return found[0]!;
}

function idOf(key: string): string {
  return parseCopyKey(key)!.id;
}

function isProtected(key: string): boolean {
  return parseCopyKey(key)?.gen === null;
}

function predKeys(key: string): string[] {
  return ((stored(key)?.preds as Array<{ key: string }> | undefined) ?? []).map((x) => x.key);
}

function requestsFor(p: Page, name: string): number {
  return p.locks.requests.filter((r) => r.name === name).length;
}

/// Removals of `key` since op `mark`, each with the window that held its id then.
function removalsOf(key: string, mark = 0): Array<string | null> {
  return watch.ops.slice(mark).filter((o) => o.op === "remove" && o.key === key).map((o) => o.holder);
}

/// A dirty tab of PATH in window "a", its copy written and proved under its protected key.
async function proved(text = "unsaved one"): Promise<{ p: Page; key: string }> {
  const p = await openPage(manager, "a");
  p.harness.resetLayout([p.harness.fileTab({ id: "t1", path: PATH, content: text, saved: SAVED })]);
  p.flush();
  await settle(p);
  vi.advanceTimersByTime(500);
  await settle(p);
  return { p, key: keyHolding(text) };
}

/// The close controller frozen for one operation, as a page's registry reads it.
function freezeFor(p: Page, operationId = "op-1", documentId = "doc-1"): void {
  p.copies.registerCloseBarrier({ frozenFor: () => ({ operationId, documentId }), covers: () => false });
}

describe("a lease", () => {
  test("asks for its allocator's lock at once, and the lifetime keeps its copy id and numbering until its load commits it", async () => {
    const { p, key } = await proved();
    const prior = idOf(key);
    const lease = p.copies.leaseAllocator(life(p));
    const askedAtOnce = requestsFor(p, lock(lease.id));
    await settle(p);

    expect({
      fresh: lease.id !== prior,
      askedAtOnce,
      holder: manager.holder(lock(lease.id)),
      copyId: copyId(p) === prior,
      ownsLease: p.copies.ownsName(life(p), lease.id),
      ownsPrior: p.copies.ownsName(life(p), prior),
      numbering: p.copies.numberingAllowed(life(p)),
    }).toEqual({ fresh: true, askedAtOnce: 1, holder: "a", copyId: true, ownsLease: false, ownsPrior: true, numbering: true });
  });

  test("committed, its id is the lifetime's copy id with the history kept; the allocator before it keeps its hold while its copy cannot be removed and is let go once a later write removed it", async () => {
    const { p, key } = await proved();
    const prior = idOf(key);
    const history = stored(key)!.history;
    watch.removeFault = (k) => k === key;
    const lease = p.copies.leaseAllocator(life(p));
    await settle(p);
    lease.commit(null);
    await settle(p);
    const first = recoveryKeys().find((k) => k.startsWith(PREFIX) && idOf(k) === lease.id) ?? null;
    const committed = {
      copyId: copyId(p) === lease.id,
      written: first !== null && isProtected(first) && stored(first)!.history === history && stored(first)!.gen === 2,
      namesPrior: first !== null && predKeys(first).includes(key),
      priorKept: localStorage.getItem(key) !== null,
      priorHolder: manager.holder(lock(prior)),
      ownsPrior: p.copies.ownsName(life(p), prior),
      ownPrior: p.copies.isOwnCopyId(prior),
    };

    watch.removeFault = null;
    const mark = watch.ops.length;
    type(p, "typed under the new allocator");
    p.copies.storeCopyNow(life(p));
    const next = keyHolding("typed under the new allocator");
    const removed = removalsOf(key, mark);
    await settle(p);

    expect({
      committed,
      next: { id: idOf(next) === lease.id, protected: isProtected(next), history: stored(next)!.history === history, namesPrior: predKeys(next).includes(key) },
      removed,
      priorGone: localStorage.getItem(key) === null,
      priorHolder: manager.holder(lock(prior)),
      ownsPrior: p.copies.ownsName(life(p), prior),
      ownPrior: p.copies.isOwnCopyId(prior),
      ownNew: p.copies.isOwnCopyId(lease.id),
      stored: p.copies.copyStatus(life(p)).stored,
    }).toEqual({
      committed: { copyId: true, written: true, namesPrior: true, priorKept: true, priorHolder: "a", ownsPrior: true, ownPrior: true },
      next: { id: true, protected: true, history: true, namesPrior: true },
      removed: ["a"],
      priorGone: true,
      priorHolder: null,
      ownsPrior: false,
      ownPrior: false,
      ownNew: true,
      stored: true,
    });
  });

  test("a later write stops naming the allocator before only once its copy reads gone", async () => {
    const { p, key } = await proved();
    watch.removeFault = (k) => k === key;
    const lease = p.copies.leaseAllocator(life(p));
    await settle(p);
    lease.commit(null);
    type(p, "second");
    p.copies.storeCopyNow(life(p));
    const whileKept = predKeys(keyHolding("second")).includes(key);
    watch.removeFault = null;
    type(p, "third");
    p.copies.storeCopyNow(life(p));
    const removing = predKeys(keyHolding("third")).includes(key);
    type(p, "fourth");
    p.copies.storeCopyNow(life(p));

    expect({ whileKept, removing, gone: localStorage.getItem(key), after: predKeys(keyHolding("fourth")).includes(key) }).toEqual({
      whileKept: true, removing: true, gone: null, after: false,
    });
  });

  test("cancelled, it gives its lock back and leaves the lifetime's allocator, and a commit after changes nothing", async () => {
    const { p, key } = await proved();
    const prior = idOf(key);
    const lease = p.copies.leaseAllocator(life(p));
    await settle(p);
    lease.cancel();
    const known = p.copies.pageLockManager()!.known(lock(lease.id));
    lease.commit(null);
    await settle(p);

    expect({
      known,
      holder: manager.holder(lock(lease.id)),
      copyId: copyId(p) === prior,
      priorHolder: manager.holder(lock(prior)),
      ownLease: p.copies.isOwnCopyId(lease.id),
      keys: recoveryKeys().filter((k) => k.startsWith(PREFIX)),
    }).toEqual({ known: false, holder: null, copyId: true, priorHolder: "a", ownLease: false, keys: [key] });
  });

  test("cancelled while its take waits, the take is withdrawn and a late grant is given back", async () => {
    const { p } = await proved();
    let release!: () => void;
    p.faults.late = { names: (n) => n.startsWith("chan:copy:"), until: new Promise<void>((r) => (release = r)) };
    const lease = p.copies.leaseAllocator(life(p));
    lease.cancel();
    release();
    await settle(p);

    expect({ asked: requestsFor(p, lock(lease.id)), waiting: manager.waiting(lock(lease.id)), holder: manager.holder(lock(lease.id)) }).toEqual({
      asked: 1, waiting: 0, holder: null,
    });
  });
});

describe("a close's discard after a rotation", () => {
  // A commit over an allocator whose take still waits withdraws the take rather than parking it, and a retired allocator keeps the hold its copy needs: a discard then removes every key the lifetime owns.
  test("an allocator whose take still waits is withdrawn at the next commit, and the discard removes every key, the retired allocator's under its own hold", async () => {
    const { p, key } = await proved();
    const prior = idOf(key);
    watch.removeFault = (k) => k === key;
    let release!: () => void;
    let first: string | null = null;
    p.faults.late = {
      names: (n) => {
        if (!n.startsWith("chan:copy:") || n === lock(prior)) return false;
        first ??= n;
        return n === first;
      },
      until: new Promise<void>((r) => (release = r)),
    };
    const pending = p.copies.leaseAllocator(life(p));
    pending.commit(null);
    type(p, "under a pending allocator");
    p.copies.storeCopyNow(life(p));
    const unprotected = keyHolding("under a pending allocator");
    const next = p.copies.leaseAllocator(life(p));
    await settle(p);
    next.commit(null);
    const withdrawn = { waiting: manager.waiting(lock(pending.id)), known: p.copies.pageLockManager()!.known(lock(pending.id)) };
    release();
    await settle(p);
    const rotated = {
      unprotected: isProtected(unprotected),
      asked: requestsFor(p, lock(pending.id)),
      withdrawn,
      lateHolder: manager.holder(lock(pending.id)),
      copyId: copyId(p) === next.id,
      priorHolder: manager.holder(lock(prior)),
      owned: p.copies.ownedByThisPage(key),
    };

    watch.removeFault = null;
    freezeFor(p);
    const targets = p.copies.prepareDiscard("op-1", [life(p)]);
    const commit = p.copies.commitDiscard("op-1", "doc-1", p.copies.documentEditRevision(), targets);
    await settle(p);

    expect({
      rotated,
      commit,
      keys: recoveryKeys().filter((k) => k.startsWith(PREFIX)),
      priorHolder: manager.holder(lock(prior)),
      holder: manager.holder(lock(next.id)),
    }).toEqual({
      rotated: {
        unprotected: false,
        asked: 1,
        withdrawn: { waiting: 0, known: false },
        lateHolder: null,
        copyId: true,
        priorHolder: "a",
        owned: true,
      },
      commit: { aborted: null, results: [{ tabLifetimeId: life(p), status: "success" }] },
      keys: [],
      priorHolder: null,
      holder: "a",
    });
  });
});

describe("a close's discard after the lock manager failed", () => {
  // The manager's word on a retired allocator's hold is gone with it: the copy that allocator protected leaves the lifetime's own keys for whoever holds its id, so a discard has nothing left it may not remove.
  test("a retired allocator's copy storage would not remove is left to its id's holder, and the discard removes the rest", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const { p, key } = await proved();
    const prior = idOf(key);
    watch.removeFault = (k) => k === key;
    const lease = p.copies.leaseAllocator(life(p));
    await settle(p);
    lease.commit(null);
    await settle(p);
    const rotated = { ownedPrior: p.copies.ownedByThisPage(key), ownsPrior: p.copies.ownsName(life(p), prior), copyId: copyId(p) === lease.id };
    p.faults.request = "throw";
    focus(p);
    await settle(p);
    const failed = { failedMidLife: p.copies.failedMidLife(), ownedPrior: p.copies.ownedByThisPage(key) };
    watch.removeFault = null;
    const mark = watch.ops.length;
    freezeFor(p);
    const commit = p.copies.commitDiscard("op-1", "doc-1", p.copies.documentEditRevision(), p.copies.prepareDiscard("op-1", [life(p)]));

    expect({ rotated, failed, commit, removedPrior: removalsOf(key, mark).length, priorKept: localStorage.getItem(key) !== null }).toEqual({
      rotated: { ownedPrior: true, ownsPrior: true, copyId: true },
      failed: { failedMidLife: true, ownedPrior: false },
      commit: { aborted: null, results: [{ tabLifetimeId: life(p), status: "success" }] },
      removedPrior: 0,
      priorKept: true,
    });
  });
});

describe("a load that threw away what its allocator had not confirmed", () => {
  test("removes the allocator's copy under its retired hold and writes no spent record", async () => {
    const { p, key } = await proved();
    const prior = idOf(key);
    const lease = p.copies.leaseAllocator(life(p));
    await settle(p);
    const mark = watch.ops.length;
    lease.commit({ id: prior, upTo: 1 });

    expect({ removed: removalsOf(key, mark), gone: localStorage.getItem(key), record: localStorage.getItem(SPENT + prior) }).toEqual({
      removed: ["a"], gone: null, record: null,
    });
  });

  test("proves the allocator's numbers spent under its retired hold when its copy cannot be removed", async () => {
    const { p, key } = await proved();
    const prior = idOf(key);
    watch.removeFault = (k) => k === key;
    const lease = p.copies.leaseAllocator(life(p));
    await settle(p);
    lease.commit({ id: prior, upTo: 1 });
    const writes = watch.ops.filter((o) => o.op === "set" && o.key === SPENT + prior).map((o) => o.holder);
    const record = JSON.parse(localStorage.getItem(SPENT + prior) ?? "null") as { id: string; upTo: number } | null;

    expect({ writes, record: record && { id: record.id, upTo: record.upTo }, kept: localStorage.getItem(key) !== null }).toEqual({
      writes: ["a"], record: { id: prior, upTo: 1 }, kept: true,
    });
  });
});

describe("a retired allocator the page loses", () => {
  test("leaves its copy to its new holder: the key leaves the lifetime's own keys, is never removed by it, and every later copy names it", async () => {
    const { p, key } = await proved();
    const prior = idOf(key);
    watch.removeFault = (k) => k === key;
    const lease = p.copies.leaseAllocator(life(p));
    await settle(p);
    lease.commit(null);
    await settle(p);
    pagehide(p, true);
    manager.client("w").request(lock(prior), { steal: true }, () => new Promise<void>(() => {})).catch(() => {});
    pageshow(p, true);
    await settle(p);
    watch.removeFault = null;
    const mark = watch.ops.length;
    type(p, "after the loss");
    p.copies.storeCopyNow(life(p));
    const next = keyHolding("after the loss");

    expect({
      owned: p.copies.ownedByThisPage(key),
      ownsPrior: p.copies.ownsName(life(p), prior),
      next: { id: idOf(next) === lease.id, namesPrior: predKeys(next).includes(key) },
      removed: removalsOf(key, mark),
      kept: stored(key)?.text,
      holder: manager.holder(lock(prior)),
    }).toEqual({
      owned: false,
      ownsPrior: false,
      next: { id: true, namesPrior: true },
      removed: [],
      kept: "unsaved one",
      holder: "w",
    });
  });
});

describe("an allocator minted in the middle of a load", () => {
  test("is asked for at once and retires the allocator before it with its hold, as a commit does", async () => {
    const { p, key } = await proved();
    const prior = idOf(key);
    watch.removeFault = (k) => k === key;
    const fresh = p.copies.freshAllocator(life(p))!;
    const askedAtOnce = requestsFor(p, lock(fresh));
    await settle(p);

    expect({
      askedAtOnce,
      copyId: copyId(p) === fresh,
      holder: manager.holder(lock(fresh)),
      priorHolder: manager.holder(lock(prior)),
      ownsPrior: p.copies.ownsName(life(p), prior),
      numbering: p.copies.numberingAllowed(life(p)),
      written: recoveryKeys().some((k) => k.startsWith(PREFIX) && idOf(k) === fresh && isProtected(k) && stored(k)?.text === "unsaved one"),
    }).toEqual({ askedAtOnce: 1, copyId: true, holder: "a", priorHolder: "a", ownsPrior: true, numbering: true, written: true });
  });

  test("is refused under an armed doubt and for a tab no longer open, and numbering waits on its grant", async () => {
    const { p } = await proved();
    let release!: () => void;
    p.faults.late = { names: (n) => n.startsWith("chan:copy:"), until: new Promise<void>((r) => (release = r)) };
    const fresh = p.copies.freshAllocator(life(p))!;
    const beforeGrant = { owns: p.copies.ownsName(life(p), fresh), numbering: p.copies.numberingAllowed(life(p)) };
    release();
    await settle(p);
    const granted = { owns: p.copies.ownsName(life(p), fresh), numbering: p.copies.numberingAllowed(life(p)) };
    pagehide(p, true);
    const inDoubt = { fresh: p.copies.freshAllocator(life(p)), owns: p.copies.ownsName(life(p), fresh), numbering: p.copies.numberingAllowed(life(p)) };
    pageshow(p, true);
    await settle(p);
    const lifetime = life(p);
    p.harness.resetLayout([]);
    p.copies.endTabLifetime(lifetime);

    expect({ beforeGrant, granted, inDoubt, closed: p.copies.freshAllocator(lifetime), owns: p.copies.ownsName(lifetime, fresh) }).toEqual({
      beforeGrant: { owns: false, numbering: false },
      granted: { owns: true, numbering: true },
      inDoubt: { fresh: null, owns: false, numbering: false },
      closed: null,
      owns: false,
    });
  });
});
