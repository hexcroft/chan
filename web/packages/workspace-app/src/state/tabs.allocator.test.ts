// @vitest-environment jsdom
//
// The allocator a pumped tab's load numbers under, in a page with Web Locks. Each load that installs a replica leases a fresh id, held by this window before the pump attaches or pushes under it, that becomes the tab lifetime's copy id once the install took it; a load that installs nothing gives it back. Edits made while that lock is pending are held unnumbered and go out once, in order, after it lands. A Reload that throws away unconfirmed numbers proves them spent under the old id's lock where its copy cannot be removed, and proves the runs it inherited from a resumed copy spent under their own ids, owing a record storage refuses, with the id's name kept, until storage takes it. A full replica copy is stored for unconfirmed edits, the last number moves to a fresh leased allocator, and a tab closed by force lets go of its ids in the step that removes it.

import { vi } from "vitest";

// The page's lock manager is one window of a FakeLockManager, installed before the registry loads; each test gets a manager of its own (`locks`, renewed in `beforeEach`), so no lock or waiter of one test reaches the next. Every request is recorded by name, and the page's callback of a granted request whose name `late.names` matches is held back until `late.until` settles, as a browser that runs the grant's task after the page's other tasks.
const { locks, requested, late } = await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const first = new FakeLockManager();
  const locks = { manager: first, inner: first.client("this-window") };
  const requested: string[] = [];
  const late: { names: (name: string) => boolean; until: Promise<void> } = { names: () => false, until: Promise.resolve() };
  type Granted = (lock: Lock | null) => unknown;
  const request = ((name: string, a: LockOptions | Granted, b?: Granted) => {
    const options = typeof a === "function" ? {} : a;
    const callback = (typeof a === "function" ? a : b!) as Granted;
    requested.push(name);
    const until = late.names(name) ? late.until : null;
    const run: Granted = until === null ? callback : (lock) => (lock === null ? callback(lock) : until.then(() => callback(lock)));
    return locks.inner.request(name, options, run as LockGrantedCallback<unknown>);
  }) as LockManager["request"];
  const query = (() => locks.inner.query()) as LockManager["query"];
  Object.defineProperty(globalThis.navigator, "locks", { value: { request, query }, configurable: true });
  return { locks, requested, late };
});

import { ChangeSet } from "@codemirror/state";
import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { FakeLockManager, settleLocks } from "../__tests__/fakeLocks";

vi.mock("./caretIndex");
// While `fault.install` is set, the install of a load's text throws, as a fault inside it would.
const fault = vi.hoisted(() => ({ install: false }));
vi.mock("./tabDocs.svelte", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./tabDocs.svelte")>();
  return {
    ...actual,
    installTabDoc: (...args: Parameters<typeof actual.installTabDoc>) => {
      if (fault.install) throw new Error("the install failed");
      return actual.installTabDoc(...args);
    },
  };
});

import "./docSyncReplica.svelte";
import { answer, blank, docSockets, goLive, installDocSockets, L1, land, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import { resetClosePreflightForTests, startClosePreflight } from "./closePreflight.svelte";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { copyKey, encodeCopy, parseCopyKey, RECOVERY_PREFIX, SPENT_PREFIX } from "./recoveryCodec";
import { copyFieldsOf, installRecoveryCopies, isOwnCopyId, pageLockManager } from "./recoveryCopies.svelte";
import { installRecoveryOffers } from "./recoveryOffers.svelte";
import type { PumpReading } from "./replica/pump";
import { applyLocalTransaction, loadReplica, MAX_SEQ, queueOf, serializeForRecovery, unprovedRetirements, type Replica } from "./replica/replica";
import { readSpent } from "./replica/spent";
import { hubFor, pumpBindingOf, replicaReading, resetTabDocsForTests } from "./tabDocs.svelte";
import {
  clearRecentlyClosedTabsForTest,
  closeFromCli,
  closeTab,
  closeTabsInPane,
  forceReloadFromDisk,
  layout,
  reloadTabFromDisk,
  replicaCopyGrounds,
  setTabContentByPerson,
  splitPane,
  type LeafNode,
} from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";
const OTHER = "other-tab";
const OTHER_PATH = "notes/b.md";

let stop: () => void = () => {};
let stopPreflight: () => void = () => {};
/// The lock manager of the running test.
let manager: FakeLockManager = locks.manager;

beforeEach(() => {
  locks.manager = new FakeLockManager();
  locks.inner = locks.manager.client("this-window");
  manager = locks.manager;
  vi.useFakeTimers();
  localStorage.clear();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  workspace.info = { root: "/w", label: "w" } as never;
  requested.length = 0;
  fault.install = false;
  late.names = () => false;
  late.until = Promise.resolve();
  installDocSockets();
  stop = installRecoveryCopies();
});

afterEach(async () => {
  if (confirmState.open) resolveConfirm(false);
  stopPreflight();
  stopPreflight = () => {};
  resetClosePreflightForTests();
  stop();
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  workspace.info = null as never;
  vi.useRealTimers();
});

async function settle(): Promise<void> {
  await turns();
  await settleLocks(10);
  flushSync();
  await turns();
}

/// Past the recovery copy's debounce.
async function store(): Promise<void> {
  await vi.advanceTimersByTimeAsync(600);
  await settle();
}

function lockOf(id: string): string {
  return `chan:copy:${id}`;
}

function clientOf(id = TAB): string {
  return hubFor(id)!.replica().clientId;
}

/// Every copy-lock name the page requested, in order.
function copyRequests(): string[] {
  return requested.filter((name) => name.startsWith("chan:copy:"));
}

async function edit(text: string, id = TAB): Promise<void> {
  expect(setTabContentByPerson(readTab(id)!, text)).toBe("applied");
  await settle();
}

/// Tab `id` loaded with "hello\n" at `path`, its pump attached and live; the lifetime.
async function live(id = TAB, path = PATH): Promise<string> {
  await load(id, "hello\n");
  await settle();
  answered.add(goLive());
  await settle();
  expect(lastDocSocket().param("path")).toBe(path);
  return readTab(id)!.tabLifetimeId;
}

interface StoredCopy {
  id: string | undefined;
  protectedKey: boolean;
  kind: string;
  history: string;
  lineage: unknown;
  queue: Array<[string, number]> | null;
}

/// Every recovery copy storage holds, as its key and envelope read.
function storedCopies(): StoredCopy[] {
  const out: StoredCopy[] = [];
  for (let i = 0; i < localStorage.length; i += 1) {
    const key = localStorage.key(i)!;
    if (!key.startsWith(RECOVERY_PREFIX)) continue;
    const parts = parseCopyKey(key);
    const v = JSON.parse(localStorage.getItem(key)!) as {
      kind: string; history: string; lineage: unknown; copy?: { queue: Array<{ client: string; seq: number }> };
    };
    out.push({
      id: parts?.id, protectedKey: parts?.gen === null, kind: v.kind, history: v.history, lineage: v.lineage,
      queue: v.copy === undefined ? null : v.copy.queue.map((u) => [u.client, u.seq]),
    });
  }
  return out;
}

function protectedCopy(): StoredCopy | undefined {
  return storedCopies().find((c) => c.protectedKey);
}

/// Sockets whose attach a test answered.
const answered = new WeakSet<object>();

/// Answers the attach of every open socket that has had no answer and sent nothing, at the version it asked for, until none is left.
async function answerAttaches(): Promise<void> {
  for (let round = 0; round < 5; round += 1) {
    const fresh = docSockets.filter((s) => !s.closed && !answered.has(s) && s.sent.length === 0);
    if (fresh.length === 0) return;
    for (const s of fresh) {
      answered.add(s);
      goLive(s, Number(s.param("version") ?? "1"));
    }
    await settle();
  }
}

/// `r` with every number below `next` given out under its allocator and landed: a page that has numbered that many edits.
function numbered(r: Replica, next: number): Replica {
  const held = new Map(r.held);
  held.set(r.clientId, { minted: next - 1, sentUpTo: next - 1, landedUpTo: next - 1, landedEpoch: L1, inherited: false });
  return { ...r, nextSeq: next, held };
}

function deferred(): { promise: Promise<void>; resolve: () => void } {
  let resolve = () => {};
  const promise = new Promise<void>((r) => (resolve = r));
  return { promise, resolve };
}

/// Holds back the page's callback of every copy-lock grant from now until the returned call.
function holdCopyGrants(): () => void {
  const gate = deferred();
  late.until = gate.promise;
  late.names = (name) => name.startsWith("chan:copy:");
  return gate.resolve;
}

describe("the allocator of a pumped load", () => {
  test("is a fresh id at a Reload in place, held by this window and the lifetime's copy id, numbering from 1 under the same history", async () => {
    resetLayout([blank(TAB)]);
    const lifetime = await live();
    const first = clientOf();
    await edit("hello!\n");
    await store();
    const before = protectedCopy();
    land();
    await settle();

    await load(TAB, "hello!\n", { authority_version: 2 });
    await settle();
    goLive(lastDocSocket(), 2);
    await settle();
    await edit("hello!!\n");
    await store();
    const second = clientOf();
    const push = lastDocSocket().lastPush();

    expect({
      lifetime: readTab(TAB)!.tabLifetimeId === lifetime,
      fresh: second !== first,
      holder: manager.holder(lockOf(second)),
      copyId: copyFieldsOf(lifetime).copyId === second,
      attachedAs: lastDocSocket().param("client") === second,
      pushed: push.updates.map((u) => [u.clientID === second, u.seq]),
      reusesLanded: push.updates.some((u) => u.clientID === first),
      storedUnder: protectedCopy()?.id === second,
      sameHistory: before !== undefined && protectedCopy()?.history === before.history,
      poisoned: hubFor(TAB)!.replica().poisoned,
    }).toEqual({
      lifetime: true,
      fresh: true,
      holder: "this-window",
      copyId: true,
      attachedAs: true,
      pushed: [[true, 1]],
      reusesLanded: false,
      storedUnder: true,
      sameHistory: true,
      poisoned: false,
    });
  });

  test("is a fresh id at a Reload from disk of a stopped pump, held by this window and the lifetime's copy id, under the same history", async () => {
    resetLayout([blank(TAB)]);
    const lifetime = await live();
    const first = clientOf();
    await edit("hello!\n");
    await store();
    const before = protectedCopy();
    land();
    await settle();
    lastDocSocket().deliver({ type: "moved" });
    await settle();

    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "hello!\n", { authority_version: 2 }));
    const reloading = forceReloadFromDisk(TAB);
    await settle();
    resolveConfirm(true);
    await reloading;
    await settle();
    goLive(lastDocSocket(), 2);
    await settle();
    await edit("hello!!\n");
    await store();
    const second = clientOf();
    const push = lastDocSocket().lastPush();

    expect({
      stop: replicaReading(TAB)?.stop ?? null,
      fresh: second !== first,
      holder: manager.holder(lockOf(second)),
      copyId: copyFieldsOf(lifetime).copyId === second,
      pushed: push.updates.map((u) => [u.clientID === second, u.seq]),
      storedUnder: protectedCopy()?.id === second,
      sameHistory: before !== undefined && protectedCopy()?.history === before.history,
      poisoned: hubFor(TAB)!.replica().poisoned,
    }).toEqual({
      stop: null,
      fresh: true,
      holder: "this-window",
      copyId: true,
      pushed: [[true, 1]],
      storedUnder: true,
      sameHistory: true,
      poisoned: false,
    });
  });

  test("stays, with its lock and the pump's binding, when the load's read fails", async () => {
    resetLayout([blank(TAB)]);
    const lifetime = await live();
    const first = clientOf();
    const binding = pumpBindingOf(readTab(TAB)!);
    const asked = copyRequests().length;

    vi.spyOn(api, "readStream").mockRejectedValue(new Error("the disk is gone"));
    await reloadTabFromDisk(TAB);
    await settle();

    expect({
      client: clientOf() === first,
      copyId: copyFieldsOf(lifetime).copyId === first,
      holder: manager.holder(lockOf(first)),
      binding: pumpBindingOf(readTab(TAB)!) === binding,
      leased: copyRequests().length - asked,
    }).toEqual({ client: true, copyId: true, holder: "this-window", binding: true, leased: 0 });
  });

  test("stays, with its lock and the pump's binding, when the install throws, and the load's own is given back", async () => {
    resetLayout([blank(TAB)]);
    const lifetime = await live();
    const first = clientOf();
    const binding = pumpBindingOf(readTab(TAB)!);
    const before = new Set(copyRequests());

    fault.install = true;
    await load(TAB, "disk text\n", { authority_version: 2 });
    fault.install = false;
    await settle();
    const leased = copyRequests().filter((name) => !before.has(name));

    expect({
      text: hubFor(TAB)!.text(),
      copyId: copyFieldsOf(lifetime).copyId === first,
      holder: manager.holder(lockOf(first)),
      binding: pumpBindingOf(readTab(TAB)!) === binding,
      leased: leased.length,
      kept: leased.filter((name) => manager.holder(name) !== null || manager.waiting(name) > 0),
    }).toEqual({ text: "hello\n", copyId: true, holder: "this-window", binding: true, leased: 1, kept: [] });
  });

  test("stays, with its lock and the pump's binding, when the pump's unconfirmed edits refuse the install, and the load's own is given back", async () => {
    resetLayout([blank(TAB)]);
    const lifetime = await live();
    const first = clientOf();
    const binding = pumpBindingOf(readTab(TAB)!);
    await edit("hello!\n");
    const before = new Set(copyRequests());

    await load(TAB, "disk text\n", { authority_version: 2 });
    await settle();
    const leased = copyRequests().filter((name) => !before.has(name));

    expect({
      text: hubFor(TAB)!.text(),
      client: clientOf() === first,
      copyId: copyFieldsOf(lifetime).copyId === first,
      holder: manager.holder(lockOf(first)),
      binding: pumpBindingOf(readTab(TAB)!) === binding,
      leased: leased.length,
      kept: leased.filter((name) => manager.holder(name) !== null || manager.waiting(name) > 0),
    }).toEqual({ text: "hello!\n", client: true, copyId: true, holder: "this-window", binding: true, leased: 1, kept: [] });
  });

  test("replaced while its grant is held back is asked for once, let go once granted, leaves no waiter, and the close's discard still succeeds", async () => {
    stopPreflight = startClosePreflight();
    resetLayout([blank(TAB)]);
    const release = holdCopyGrants();
    await load(TAB, "hello\n");
    await settle();
    const first = clientOf();
    await load(TAB, "hello\n");
    await settle();
    const second = clientOf();
    late.names = () => false;
    await load(TAB, "hello\n");
    await settle();
    const third = clientOf();
    goLive();
    await settle();
    await edit("hello!\n");
    await store();
    const storedBefore = protectedCopy()?.id === third;
    release();
    await settle();
    const ids = [first, second, third];
    const asks = ids.map((id) => requested.filter((name) => name === lockOf(id)).length);
    const holders = ids.map((id) => manager.holder(lockOf(id)));
    const waiting = ids.map((id) => manager.waiting(lockOf(id)));
    const strays = copyRequests().filter((name) => name !== lockOf(third) && (manager.holder(name) !== null || manager.waiting(name) > 0));

    const closing = closeTab("pane-test", TAB);
    for (let i = 0; i < 40 && !confirmState.open; i++) await vi.advanceTimersByTimeAsync(100);
    const asked = confirmState.open;
    resolveConfirm(true);
    await closing;
    await settle();

    expect({ distinct: new Set(ids).size, storedBefore, asks, holders, waiting, strays, asked, open: readTab(TAB) !== undefined, copies: storedCopies().length })
      .toEqual({
        distinct: 3,
        storedBefore: true,
        asks: [1, 1, 1],
        holders: [null, null, "this-window"],
        waiting: [0, 0, 0],
        strays: [],
        asked: true,
        open: false,
        copies: 0,
      });
  });
});

describe("Reload from disk over a missing file's unconfirmed edits", () => {
  test("proves the old allocator's queued numbers spent, under its lock, when its copy cannot be removed", async () => {
    resetLayout([blank(TAB)]);
    await live();
    const first = clientOf();
    await edit("hello!\n");
    lastDocSocket().deliver({ type: "removed" });
    await settle();
    const ownKey = (key: string) => key.startsWith(RECOVERY_PREFIX) && parseCopyKey(key)?.id === first && parseCopyKey(key)?.gen === null;
    const removeItem = Storage.prototype.removeItem;
    vi.spyOn(Storage.prototype, "removeItem").mockImplementation(function (this: Storage, key: string) {
      if (ownKey(key)) throw new DOMException("refused", "InvalidStateError");
      removeItem.call(this, key);
    });
    const spentWrites: Array<string | null> = [];
    const setItem = Storage.prototype.setItem;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
      if (key === SPENT_PREFIX + first) spentWrites.push(manager.holder(lockOf(first)));
      setItem.call(this, key, value);
    });

    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "disk text\n", { authority_version: 2 }));
    const reloading = forceReloadFromDisk(TAB);
    await settle();
    resolveConfirm(true);
    await reloading;
    await settle();
    const spent = readSpent(first);

    expect({
      text: hubFor(TAB)!.text(),
      fresh: clientOf() !== first,
      keptOld: storedCopies().some((c) => c.id === first && c.protectedKey),
      spent: spent.state === "spent" ? spent.record.upTo : spent.state,
      writtenUnderLock: spentWrites.length > 0 && spentWrites.every((holder) => holder === "this-window"),
    }).toEqual({ text: "disk text\n", fresh: true, keptOld: true, spent: 1, writtenUnderLock: true });
  });
});

describe("Reload from disk over a missing file's edits that include a resumed copy's run", () => {
  let stopOffers: () => void = () => {};
  beforeEach(() => {
    stopOffers = installRecoveryOffers();
  });
  afterEach(() => {
    stopOffers();
  });

  /// A copy another page left of "hello\n" with "typed\n" appended, numbered 1 under `id` and not confirmed, its lock free; its lineage names `id` through `upTo`, so numbers past 1 are a run no queue carries.
  function plantQueued(id: string, upTo = 1): void {
    const loaded = loadReplica({
      workspaceWindow: true, draft: false, editableText: true, content: "hello\n",
      authorityEpoch: L1, authorityVersion: 1, mtimeNs: "2000", maxEditableBytes: 2_097_152,
    }, id);
    const copy = serializeForRecovery(applyLocalTransaction(loaded, ChangeSet.of({ from: 6, insert: "typed\n" }, 6)).replica);
    const at = { root: "/w", draft: false, part: PATH };
    localStorage.setItem(copyKey(at, id, null), encodeCopy({
      format: 2, kind: "replica", ...at, id, history: `h-${id}`, gen: 1, preds: [], writtenAt: Date.now(), lock: true,
      lineage: [{ id, upTo }], unverifiedLost: [], copy,
    }));
  }

  /// The tab loaded over "hello\n", which resumes the copy of `inherited` (its lineage through `upTo`); the person types on; the file goes. The tab's own allocator.
  async function resumedThenGone(inherited: string, upTo = 1): Promise<string> {
    plantQueued(inherited, upTo);
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    await settle();
    goLive(lastDocSocket(), 1);
    await settle();
    await edit("hello\ntyped\nmore\n");
    lastDocSocket().deliver({ type: "removed" });
    await settle();
    const own = clientOf();
    expect(queueOf(hubFor(TAB)!.replica()).map((u) => [u.client === own ? "own" : u.client, u.seq])).toEqual([[inherited, 1], ["own", 1]]);
    return own;
  }

  /// Reload from disk, answered yes, over "disk text\n".
  async function reloadFromDisk(): Promise<void> {
    vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "disk text\n", { authority_version: 2 }));
    const reloading = forceReloadFromDisk(TAB);
    await settle();
    resolveConfirm(true);
    await reloading;
    await settle();
  }

  test("proves the inherited run spent under its own id's lock, beside the old allocator's, when the copy cannot be removed", async () => {
    const own = await resumedThenGone("x");
    const ownKey = (key: string) => key.startsWith(RECOVERY_PREFIX) && parseCopyKey(key)?.id === own && parseCopyKey(key)?.gen === null;
    const removeItem = Storage.prototype.removeItem;
    vi.spyOn(Storage.prototype, "removeItem").mockImplementation(function (this: Storage, key: string) {
      if (ownKey(key)) throw new DOMException("refused", "InvalidStateError");
      removeItem.call(this, key);
    });
    const spentWrites: Array<string | null> = [];
    const setItem = Storage.prototype.setItem;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
      if (key === `${SPENT_PREFIX}x`) spentWrites.push(manager.holder(lockOf("x")));
      setItem.call(this, key, value);
    });

    await reloadFromDisk();
    const spent = (id: string) => {
      const read = readSpent(id);
      return read.state === "spent" ? read.record.upTo : read.state;
    };

    expect({
      text: hubFor(TAB)!.text(),
      keptOld: storedCopies().some((c) => c.id === own && c.protectedKey),
      spent: { own: spent(own), inherited: spent("x") },
      writtenUnderLock: spentWrites.length > 0 && spentWrites.every((holder) => holder === "this-window"),
    }).toEqual({ text: "disk text\n", keptOld: true, spent: { own: 1, inherited: 1 }, writtenUnderLock: true });
  });

  test("keeps owing an inherited run's spent record storage refuses, with its name held, and proves it once storage takes it, so the copy it cannot remove names no unspent run", async () => {
    const own = await resumedThenGone("x");
    const ownKey = (key: string) => key.startsWith(RECOVERY_PREFIX) && parseCopyKey(key)?.id === own && parseCopyKey(key)?.gen === null;
    const removeItem = Storage.prototype.removeItem;
    vi.spyOn(Storage.prototype, "removeItem").mockImplementation(function (this: Storage, key: string) {
      if (ownKey(key)) throw new DOMException("refused", "InvalidStateError");
      removeItem.call(this, key);
    });
    let full = true;
    const setItem = Storage.prototype.setItem;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
      if (full && key === `${SPENT_PREFIX}x`) throw new DOMException("full", "QuotaExceededError");
      setItem.call(this, key, value);
    });

    await reloadFromDisk();
    const owed = { spentX: readSpent("x").state, holderX: manager.holder(lockOf("x")) };
    // Storage takes the record again from here on.
    full = false;
    await vi.advanceTimersByTimeAsync(120_000);
    await settle();
    const old = storedCopies().filter((c) => c.id === own && c.protectedKey);
    const covered = (client: string, seq: number) => {
      const read = readSpent(client);
      return read.state === "spent" && read.record.upTo >= seq;
    };

    expect({
      text: hubFor(TAB)!.text(),
      owed,
      spentX: readSpent("x").state,
      oldCopies: old.length,
      unspent: old.flatMap((c) => c.queue ?? []).filter(([client, seq]) => !covered(client, seq)),
    }).toEqual({ text: "disk text\n", owed: { spentX: "absent", holderX: "this-window" }, spentX: "spent", oldCopies: 1, unspent: [] });
  });

  test("proves an inherited run spent through the highest number its copy's lineage retired, past its queue", async () => {
    // Storage refuses the record of `x` until the reload, so the retired run past the queue is still unproved when the reload throws it away.
    let full = true;
    const setItem = Storage.prototype.setItem;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
      if (full && key === `${SPENT_PREFIX}x`) throw new DOMException("full", "QuotaExceededError");
      setItem.call(this, key, value);
    });
    const own = await resumedThenGone("x", 2);
    const ownKey = (key: string) => key.startsWith(RECOVERY_PREFIX) && parseCopyKey(key)?.id === own && parseCopyKey(key)?.gen === null;
    const removeItem = Storage.prototype.removeItem;
    vi.spyOn(Storage.prototype, "removeItem").mockImplementation(function (this: Storage, key: string) {
      if (ownKey(key)) throw new DOMException("refused", "InvalidStateError");
      removeItem.call(this, key);
    });
    const retired = unprovedRetirements(hubFor(TAB)!.replica());
    full = false;

    await reloadFromDisk();
    const spent = readSpent("x");

    expect({ retired, text: hubFor(TAB)!.text(), spentX: spent.state === "spent" ? spent.record.upTo : spent.state })
      .toEqual({ retired: [{ id: "x", upTo: 2 }], text: "disk text\n", spentX: 2 });
  });
});

describe("a pumped tab's pump", () => {
  test("attaches only once its allocator is granted, and an edit made meanwhile goes out once, numbered 1 under it", async () => {
    resetLayout([blank(TAB)]);
    const release = holdCopyGrants();
    await load(TAB, "hello\n");
    await settle();
    await vi.advanceTimersByTimeAsync(5_000);
    await settle();
    const id = clientOf();
    const sockets = docSockets.length;
    await edit("hello!\n");
    const reading = replicaReading(TAB);
    const whileWaiting = {
      sockets: docSockets.length,
      queued: queueOf(hubFor(TAB)!.replica()).length,
      held: reading?.numberingHeld,
      awaiting: reading?.awaitingOwner === id,
      status: reading?.status,
    };

    release();
    await settle();
    goLive();
    await settle();
    const pushes = lastDocSocket().pushes().flatMap((p) => p.updates.map((u) => [u.clientID === id, u.seq]));

    expect({ sockets, whileWaiting, attachedAs: lastDocSocket().param("client") === id, pushes, text: hubFor(TAB)!.text() }).toEqual({
      sockets: 0,
      whileWaiting: { sockets: 0, queued: 0, held: true, awaiting: true, status: "unsaved" },
      attachedAs: true,
      pushes: [[true, 1]],
      text: "hello!\n",
    });
  });

  test("stores an unconfirmed edit as a full replica copy under its allocator, with the lineage of its numbers", async () => {
    resetLayout([blank(TAB)]);
    await live();
    const id = clientOf();
    await edit("hello!\n");
    await store();
    const copy = protectedCopy();

    expect({ storedUnder: copy?.id === id, kind: copy?.kind, queue: copy?.queue?.map(([client, seq]) => [client === id, seq]), lineage: copy?.lineage })
      .toEqual({ storedUnder: true, kind: "replica", queue: [[true, 1]], lineage: [{ id, upTo: 1 }] });
  });
});

describe("the last number", () => {
  test("an edit there moves numbering to a fresh allocator the lifetime leases and this window holds", async () => {
    resetLayout([blank(TAB)]);
    const lifetime = await live();
    const hub = hubFor(TAB)!;
    const first = clientOf();
    hub.applyStep({ replica: numbered(hub.replica(), MAX_SEQ), viewChange: null, outcome: "seeded" });
    await settle();

    await edit("hello!\n");
    await answerAttaches();
    const second = clientOf();
    const pushes = docSockets.flatMap((s) => s.pushes()).flatMap((p) => p.updates.map((u) => [u.clientID === second, u.seq]));

    expect({ fresh: second !== first, copyId: copyFieldsOf(lifetime).copyId === second, holder: manager.holder(lockOf(second)), pushes })
      .toEqual({ fresh: true, copyId: true, holder: "this-window", pushes: [[true, 1]] });
  });

  test("input held behind the last number's run takes a fresh allocator the lifetime leases once that run lands", async () => {
    resetLayout([blank(TAB)]);
    const lifetime = await live();
    const hub = hubFor(TAB)!;
    const first = clientOf();
    hub.applyStep({ replica: numbered(hub.replica(), MAX_SEQ - 1), viewChange: null, outcome: "seeded" });
    await settle();
    await edit("hello!\n");
    const last = lastDocSocket().lastPush();
    await edit("hello!!\n");
    const held = hub.replica().heldInput !== null;

    land();
    await settle();
    await answerAttaches();
    const second = clientOf();
    const pushes = docSockets.flatMap((s) => s.pushes()).flatMap((p) => p.updates.map((u) => [u.clientID === first ? "first" : u.clientID === second ? "second" : "other", u.seq]));

    expect({
      lastNumber: last.updates.map((u) => u.seq),
      held,
      fresh: second !== first,
      copyId: copyFieldsOf(lifetime).copyId === second,
      holder: manager.holder(lockOf(second)),
      pushes,
    }).toEqual({
      lastNumber: [MAX_SEQ - 1],
      held: true,
      fresh: true,
      copyId: true,
      holder: "this-window",
      pushes: [["first", MAX_SEQ - 1], ["second", 1]],
    });
  });
});

describe("a pumped tab closed by force", () => {
  test("lets go of its allocator and its ids in the step that removes it, while another open tab keeps its own", async () => {
    resetLayout([blank(TAB), blank(OTHER, OTHER_PATH)]);
    const lifetime = await live();
    const otherLifetime = await live(OTHER, OTHER_PATH);
    const id = copyFieldsOf(lifetime).copyId!;
    const otherId = copyFieldsOf(otherLifetime).copyId!;
    const locks = pageLockManager()!;
    const before = { own: isOwnCopyId(id), known: locks.known(lockOf(id)) };

    const closing = closeTab("pane-test", TAB, { force: true });
    const sameStep = { open: readTab(TAB) !== undefined, own: isOwnCopyId(id), known: locks.known(lockOf(id)) };
    await closing;
    await settle();

    expect({
      before,
      sameStep,
      holder: manager.holder(lockOf(id)),
      other: { own: isOwnCopyId(otherId), holder: manager.holder(lockOf(otherId)) },
    }).toEqual({
      before: { own: true, known: true },
      sameStep: { open: false, own: false, known: false },
      holder: null,
      other: { own: true, holder: "this-window" },
    });
  });

  test("with its pane lets go of its allocator and its ids in the step that removes it, while a tab of another pane keeps its own", async () => {
    resetLayout([blank(TAB)]);
    const paneB = splitPane("pane-test", "row", "after", false)!;
    const leaf = layout.nodes[paneB] as LeafNode;
    leaf.tabs = [blank(OTHER, OTHER_PATH)];
    leaf.activeTabId = OTHER;
    await settle();
    const lifetime = await live();
    const otherLifetime = await live(OTHER, OTHER_PATH);
    const id = copyFieldsOf(lifetime).copyId!;
    const otherId = copyFieldsOf(otherLifetime).copyId!;
    const locks = pageLockManager()!;
    const before = { own: isOwnCopyId(id), known: locks.known(lockOf(id)) };

    // Microtasks queued while the close runs wait until it has returned, so what the page shows then is what the close's own steps left, before any effect of the page ran.
    const waiting: Array<() => void> = [];
    const queue = globalThis.queueMicrotask;
    globalThis.queueMicrotask = (fn: () => void) => void waiting.push(fn);
    let sameStep: { open: boolean; own: boolean; known: boolean };
    try {
      await closeTabsInPane("pane-test", { force: true });
      sameStep = { open: readTab(TAB) !== undefined, own: isOwnCopyId(id), known: locks.known(lockOf(id)) };
    } finally {
      globalThis.queueMicrotask = queue;
      for (const fn of waiting.splice(0)) fn();
    }
    await settle();

    expect({
      before,
      sameStep,
      holder: manager.holder(lockOf(id)),
      other: { open: readTab(OTHER) !== undefined, own: isOwnCopyId(otherId), holder: manager.holder(lockOf(otherId)) },
    }).toEqual({
      before: { own: true, known: true },
      sameStep: { open: false, own: false, known: false },
      holder: null,
      other: { open: true, own: true, holder: "this-window" },
    });
  });

  test("from the command line, out of its pane, lets go of its allocator and its ids, while another open tab keeps its own", async () => {
    resetLayout([blank(TAB), blank(OTHER, OTHER_PATH)]);
    const lifetime = await live();
    const otherLifetime = await live(OTHER, OTHER_PATH);
    const id = copyFieldsOf(lifetime).copyId!;
    const otherId = copyFieldsOf(otherLifetime).copyId!;
    const locks = pageLockManager()!;
    const before = { own: isOwnCopyId(id), known: locks.known(lockOf(id)) };

    // Microtasks queued while the close runs wait until it has returned, so what the page shows then is what the close's own steps left, before any effect of the page ran.
    const waiting: Array<() => void> = [];
    const queue = globalThis.queueMicrotask;
    globalThis.queueMicrotask = (fn: () => void) => void waiting.push(fn);
    let report: Awaited<ReturnType<typeof closeFromCli>>;
    let sameStep: { open: boolean; own: boolean; known: boolean };
    try {
      report = await closeFromCli({
        tabIds: [TAB], paneIds: ["pane-test"], force: true, detach: true, receivedAt: Date.now(), blockReason: () => null,
      });
      sameStep = { open: readTab(TAB) !== undefined, own: isOwnCopyId(id), known: locks.known(lockOf(id)) };
    } finally {
      globalThis.queueMicrotask = queue;
      for (const fn of waiting.splice(0)) fn();
    }
    await settle();

    expect({
      closed: report.closed.length,
      before,
      sameStep,
      holder: manager.holder(lockOf(id)),
      other: { open: readTab(OTHER) !== undefined, own: isOwnCopyId(otherId), holder: manager.holder(lockOf(otherId)) },
    }).toEqual({
      closed: 1,
      before: { own: true, known: true },
      sameStep: { open: false, own: false, known: false },
      holder: null,
      other: { open: true, own: true, holder: "this-window" },
    });
  });
});

test("a run held for want of a fresh allocator offers Save a copy", () => {
  const reading: PumpReading = {
    status: "unsaved", recordFailure: null, flushError: null, conflict: false, conflictDisk: null, stop: null, missing: false, unchecked: false,
    sizeBlocked: "no-allocator", exchangeRefused: null, numberingHeld: false, awaitingOwner: null, verifying: false,
  };

  expect(replicaCopyGrounds(reading)).toEqual(["no-allocator"]);
});
