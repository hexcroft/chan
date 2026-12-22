// @vitest-environment jsdom
//
// The registry's copies of a pumped tab: what it stores of a replica, what a lost lock does to the replica, and the way out of a tab that waits on another window.
//
// A pumped tab's copy holds the replica whole, under the protected key of the allocator it numbers under, with the lineage of every id whose numbers its text may carry; the hub learns its revision is stored only from such a copy. A copy storage refuses whole, or a replica holding input it could not number, is stored as its text with the same lineage under the same key. A change of what the copy is made of that leaves the text as it is (a queue that lands) makes the copy stale until it is written again.
//
// A lost allocator keeps what it numbered under its own id: input held unnumbered is numbered under it, the replica moves to a fresh allocator, the lost id is distrusted, every copy carries the loss until the lost id's spent record is proved under its own lock, and the tab says it waits while another window holds that lock.
//
// Each tab here is bound to a hub made with the page's own mirror module, with no pump: the test plays the server's part through the engine. Each page is loaded through `openPage` over the one jsdom localStorage and one FakeLockManager, with fake timers for the 500 ms debounce.

import { ChangeSet } from "@codemirror/state";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import {
  closePages,
  copyPath,
  echoHead,
  EPOCH,
  HUB_BUDGET,
  holdName,
  liveReplica,
  openPage,
  pagehide,
  pageshow,
  plantReplica,
  pushHead,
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
import { storedCopies } from "../__tests__/recoveryStorage";
import { copyKey, copyPathPrefix, copyUnits, encodeCopy, parseCopyKey, RECOVERY_BUDGET_UNITS, type Lineage } from "./recoveryCodec";
import type { Mirror } from "./replica/mirror";
import { applyLocalTransaction, loadReplica, MAX_SEQ, replicaText, restoreFromRecovery, serializeForRecovery } from "./replica/replica";
import type { ReplicaCopy } from "./replica/wire";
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

const quota = (): DOMException => new DOMException("full", "QuotaExceededError");

function lock(id: string): string {
  return `chan:copy:${id}`;
}

function tab(p: Page): FileTab {
  const t = p.harness.readTab("t1");
  if (!t) throw new Error("no tab t1");
  return t;
}

/// The protected key of `id` at PATH.
function keyOf(id: string): string {
  return copyKey(copyPath(PATH), id, null);
}

interface Pumped {
  p: Page;
  host: ReplicaHost;
  hub: Mirror;
  /// The allocator the replica numbers under: the lifetime's copy id.
  id: string;
  lifetime: string;
}

/// A tab of PATH in window "a" whose text a hub holds, numbering under the lifetime's allocator once its lock is granted, attached and clean. `numbering` stands for the registry's word on whether the hub may number now.
async function pumped(numbering: () => boolean = () => true): Promise<Pumped> {
  const p = await openPage(manager, "a");
  const host = replicaHost(p);
  p.harness.resetLayout([p.harness.fileTab({ id: "t1", path: PATH, content: SAVED, saved: SAVED })]);
  p.flush();
  await settle(p);
  const lifetime = tab(p).tabLifetimeId;
  const id = p.copies.copyFieldsOf(lifetime).copyId!;
  const hub = host.bind("t1", liveReplica(p, SAVED, id), { numbering });
  p.flush();
  return { p, host, hub, id, lifetime };
}

/// The person's edit of the hub's whole text, as a view's typing reaches it.
function type(t: Pumped, text: string): void {
  t.hub.personWrite(text);
  t.p.flush();
}

async function debounce(p: Page): Promise<void> {
  vi.advanceTimersByTime(500);
  await settle(p);
}

/// The replica a stored copy holds, as its queued numbers by client.
function queued(key: string): Array<[string, number]> | null {
  const copy = stored(key)?.copy as { queue: Array<{ client: string; seq: number }> } | undefined;
  return copy ? copy.queue.map((u) => [u.client, u.seq]) : null;
}

/// The value of the latest copy of PATH written.
function lastCopy(): Record<string, unknown> | null {
  const op = watch.ops.filter((o) => o.op === "set" && o.key.startsWith(PREFIX)).at(-1);
  return op?.value === undefined ? null : (JSON.parse(op.value) as Record<string, unknown>);
}

function lostIds(value: Record<string, unknown> | null): string[] {
  return ((value?.unverifiedLost as Array<{ id: string }> | undefined) ?? []).map((x) => x.id);
}

/// The allocator of `t` is lost in a back/forward cache stay and window "w" takes it, as a claimer of its copy would, while its first number is queued and sent. Answers the lost id.
async function loseToW(t: Pumped): Promise<string> {
  type(t, "saved\none\n");
  pushHead(t.p, t.hub);
  await debounce(t.p);
  pagehide(t.p, true);
  manager.evict("a");
  holdName(manager, "w", lock(t.id));
  pageshow(t.p, true);
  await settle(t.p);
  return t.id;
}

/// A load of `text` that installs a fresh replica under an allocator it leased and commits it, as a reload's install does: `discarded` names what it threw away under the allocator the replica before numbered under.
function reload(t: Pumped, text: string, discarded: { upTo: number } | null = null, load = 2): Mirror {
  const lease = t.p.copies.leaseAllocator(t.lifetime);
  const under = t.hub.replica().clientId;
  const hub = t.host.bind("t1", liveReplica(t.p, text, lease.id), {}, load);
  t.p.tabs.setTabContent(tab(t.p), text);
  lease.commit(discarded === null ? null : { id: under, upTo: discarded.upTo });
  return hub;
}

function requestsFor(p: Page, name: string): number {
  return p.locks.requests.filter((r) => r.name === name).length;
}

describe("the whole replica", () => {
  test("an unconfirmed edit is stored whole under the allocator's protected key, with its lineage, and only that copy tells the hub its revision is stored", async () => {
    const t = await pumped();
    type(t, "saved\ntyped\n");
    await debounce(t.p);
    const key = keyOf(t.id);
    const r = t.hub.replica();
    const status = t.p.copies.copyStatus(t.lifetime);
    const first = {
      kind: stored(key)?.kind,
      lock: stored(key)?.lock,
      queue: queued(key)?.map(([client, seq]) => [client === t.id, seq]),
      lineage: stored(key)?.lineage,
      status: { stored: status.stored, form: status.form },
      storedRevision: r.storedRevision === r.revision,
      read: storedCopies(PATH).map((c) => [c.kind, c.text]),
    };

    watch.writeFault = () => quota();
    type(t, "saved\ntyped\nagain\n");
    await debounce(t.p);
    const refused = t.p.copies.copyStatus(t.lifetime);
    const after = t.hub.replica();

    expect({
      first,
      refused: { stored: refused.stored, failure: refused.failure, storedRevision: after.storedRevision < after.revision },
    }).toEqual({
      first: {
        kind: "replica", lock: true, queue: [[true, 1]], lineage: [{ id: t.id, upTo: 1 }], status: { stored: true, form: "full" }, storedRevision: true,
        read: [["replica", "saved\ntyped\n"]],
      },
      refused: { stored: false, failure: "quota", storedRevision: true },
    });
  });

  test("a queue that lands with the text unchanged makes the copy stale, and the debounce stores the queue left", async () => {
    const t = await pumped();
    type(t, "saved\none\n");
    type(t, "saved\none\ntwo\n");
    await debounce(t.p);
    const key = keyOf(t.id);
    const before = queued(key)?.map(([, seq]) => seq);
    pushHead(t.p, t.hub);
    echoHead(t.p, t.hub);
    t.p.flush();
    const landed = { text: tab(t.p).content, stored: t.p.copies.copyStatus(t.lifetime).stored };
    await debounce(t.p);

    expect({
      before,
      landed,
      after: queued(key)?.map(([, seq]) => seq),
      stored: t.p.copies.copyStatus(t.lifetime).stored,
    }).toEqual({ before: [1, 2], landed: { text: "saved\none\ntwo\n", stored: false }, after: [2], stored: true });
  });

  test("a whole copy storage refuses at quota is stored as its text in place, with the same lineage, and the hub is not told it is stored", async () => {
    const t = await pumped();
    watch.writeFault = (_key, value) => (value.includes('"kind":"replica"') ? quota() : undefined);
    type(t, "saved\ntyped\n");
    await debounce(t.p);
    const key = keyOf(t.id);
    const status = t.p.copies.copyStatus(t.lifetime);
    const r = t.hub.replica();

    expect({
      keys: recoveryKeys().filter((k) => k.startsWith(PREFIX)),
      kind: stored(key)?.kind,
      text: stored(key)?.text,
      lineage: stored(key)?.lineage,
      status: { stored: status.stored, form: status.form, failure: status.failure },
      storedRevision: r.storedRevision === r.revision,
    }).toEqual({
      keys: [key],
      kind: "text",
      text: "saved\ntyped\n",
      lineage: [{ id: t.id, upTo: 1 }],
      status: { stored: true, form: "text", failure: null },
      storedRevision: false,
    });
  });

  test("when the text copy is refused too, the tab names the refusal of the whole copy", async () => {
    const t = await pumped();
    watch.writeFault = (key, value) =>
      key.startsWith(PREFIX) ? (value.includes('"kind":"replica"') ? quota() : new DOMException("refused", "UnknownError")) : undefined;
    type(t, "saved\ntyped\n");
    await debounce(t.p);
    const status = t.p.copies.copyStatus(t.lifetime);

    expect({ keys: recoveryKeys(), stored: status.stored, failure: status.failure }).toEqual({ keys: [], stored: false, failure: "quota" });
  });

  test("input held unnumbered is stored as text, with the number it will take in the lineage", async () => {
    let numbering = true;
    const t = await pumped(() => numbering);
    type(t, "saved\none\n");
    numbering = false;
    type(t, "saved\none\nheld\n");
    await debounce(t.p);
    const key = keyOf(t.id);
    const status = t.p.copies.copyStatus(t.lifetime);

    expect({
      kind: stored(key)?.kind,
      text: stored(key)?.text,
      lineage: stored(key)?.lineage,
      status: { stored: status.stored, form: status.form },
    }).toEqual({ kind: "text", text: "saved\none\nheld\n", lineage: [{ id: t.id, upTo: 2 }], status: { stored: true, form: "text" } });
  });
});

describe("a lost allocator", () => {
  test("keeps its work under its own id: held input is numbered under it, the replica moves to a fresh allocator, the lost id is distrusted, every copy carries the loss across a second loss, and its spent record is proved under its own lock once another window lets it go", async () => {
    let numbering = true;
    const t = await pumped(() => numbering);
    const F = t.id;
    type(t, "saved\none\n");
    pushHead(t.p, t.hub);
    numbering = false;
    type(t, "saved\none\ntwo\n");
    numbering = true;
    await debounce(t.p);
    const preLoss = keyOf(F);

    pagehide(t.p, true);
    manager.evict("a");
    holdName(manager, "w", lock(F));
    pageshow(t.p, true);
    await settle(t.p);
    const r1 = t.hub.replica();
    const F2 = r1.clientId;
    const firstLoss = {
      fresh: F2 !== F && t.p.copies.copyFieldsOf(t.lifetime).copyId === F2,
      queue: t.p.replica.queueOf(r1).map((u) => [u.client === F, u.seq]),
      inherited: r1.held.get(F)?.inherited,
      sentUpTo: r1.held.get(F)?.sentUpTo,
      distrusted: [...r1.distrusted].map((id) => id === F),
      text: tab(t.p).content,
      suspended: t.p.copies.copyStatus(t.lifetime).suspended,
      record: localStorage.getItem(SPENT + F),
      holder: manager.holder(lock(F)),
    };

    type(t, "saved\none\ntwo\nthree\n");
    t.p.copies.storeCopyNow(t.lifetime);
    const second = lastCopy();
    const carried = { lost: lostIds(second).map((id) => id === F), key: (second?.unverifiedLost as Array<{ key: string | null }>)[0]?.key === preLoss };

    pagehide(t.p, true);
    manager.evict("a");
    pageshow(t.p, true);
    await settle(t.p);
    const r2 = t.hub.replica();
    t.p.copies.storeCopyNow(t.lifetime);
    const secondLoss = {
      fresh: r2.clientId !== F2 && r2.clientId !== F,
      distrusted: [...r2.distrusted].map((id) => (id === F ? "F" : id === F2 ? "F2" : "other")).sort(),
      lost: lostIds(lastCopy()).map((id) => (id === F ? "F" : id === F2 ? "F2" : "other")).sort(),
      suspended: t.p.copies.copyStatus(t.lifetime).suspended,
    };

    manager.kill("w");
    await settle(t.p);
    const writes = watch.ops.filter((o) => o.op === "set" && o.key === SPENT + F).map((o) => o.holder);
    const record = JSON.parse(localStorage.getItem(SPENT + F) ?? "null") as { upTo: number } | null;

    expect({
      firstLoss,
      carried,
      secondLoss,
      proved: { writes, upTo: record?.upTo, holder: manager.holder(lock(F)) },
      lost: lostIds(lastCopy()).map((id) => id === F2),
      suspended: t.p.copies.copyStatus(t.lifetime).suspended,
    }).toEqual({
      firstLoss: {
        fresh: true,
        queue: [[true, 1], [true, 2]],
        inherited: true,
        sentUpTo: 2,
        distrusted: [true],
        text: "saved\none\ntwo\n",
        suspended: true,
        record: null,
        holder: "w",
      },
      carried: { lost: [true], key: true },
      secondLoss: { fresh: true, distrusted: ["F", "F2"], lost: ["F", "F2"], suspended: true },
      proved: { writes: ["a"], upTo: 2, holder: "a" },
      lost: [true],
      suspended: false,
    });
  });
});

describe("a lost id granted back while a doubt is armed", () => {
  test("has no spent record written until the wake check ends the doubt, and then under its own lock", async () => {
    const t = await pumped();
    const F = await loseToW(t);
    const waiting = { suspended: t.p.copies.copyStatus(t.lifetime).suspended, record: localStorage.getItem(SPENT + F), holder: manager.holder(lock(F)) };
    // The page sleeps again; "w" goes while it sleeps, so F's grant reaches the page under the doubt, and an edit runs a settle of the names it wants.
    pagehide(t.p, true);
    manager.kill("w");
    await settle(t.p);
    type(t, "saved\none\ntwo\n");
    await settle(t.p);
    const writes = (): Array<string | null> => watch.ops.filter((o) => o.op === "set" && o.key === SPENT + F).map((o) => o.holder);
    const inDoubt = { armed: t.p.copies.doubtArmed(), holder: manager.holder(lock(F)), writes: writes() };
    pageshow(t.p, true);
    await settle(t.p);

    expect({ waiting, inDoubt, after: { armed: t.p.copies.doubtArmed(), writes: writes(), upTo: (stored(SPENT + F) as { upTo: number } | null)?.upTo } }).toEqual({
      waiting: { suspended: true, record: null, holder: "w" },
      inDoubt: { armed: true, holder: "a", writes: [] },
      after: { armed: false, writes: ["a"], upTo: 1 },
    });
  });
});

describe("keeping the text as a copy", () => {
  test("proves a text copy of its own with the whole lineage, proves the held allocator's record, removes the protected copy under its lock, and keeps the lock until the next load installs", async () => {
    const t = await pumped();
    type(t, "saved\nmine\n");
    await debounce(t.p);
    const protectedKey = keyOf(t.id);
    const history = stored(protectedKey)!.history;
    const mark = watch.ops.length;
    const result = t.p.copies.keepTextAsCopy(t.lifetime);
    const since = watch.ops.slice(mark);
    await settle(t.p);
    const escape = recoveryKeys().filter((k) => k.startsWith(PREFIX) && k !== protectedKey);
    const parts = escape.length === 1 ? parseCopyKey(escape[0]!) : null;
    const value = escape.length === 1 ? stored(escape[0]!) : null;
    await debounce(t.p);
    const status = t.p.copies.copyStatus(t.lifetime);
    const kept = { holder: manager.holder(lock(t.id)), owns: t.p.copies.ownsName(t.lifetime, t.id), status: { stored: status.stored, form: status.form } };
    reload(t, "disk\n");
    await settle(t.p);

    expect({
      result,
      escape: {
        count: escape.length,
        gen: parts?.gen,
        fresh: parts !== null && parts.id !== t.id,
        kind: value?.kind,
        text: value?.text,
        lineage: value?.lineage,
        history: value !== null && value.history !== history,
        own: parts !== null && t.p.copies.isOwnCopyId(parts.id),
      },
      record: since.filter((o) => o.key === SPENT + t.id).map((o) => [o.op, o.holder]),
      removed: since.filter((o) => o.key === protectedKey).map((o) => [o.op, o.holder]),
      gone: localStorage.getItem(protectedKey),
      kept,
      reloaded: manager.holder(lock(t.id)),
      after: recoveryKeys().filter((k) => k.startsWith(PREFIX)),
    }).toEqual({
      result: "kept",
      escape: { count: 1, gen: 1, fresh: true, kind: "text", text: "saved\nmine\n", lineage: [{ id: t.id, upTo: 1 }], history: true, own: false },
      record: [["set", "a"]],
      removed: [["remove", "a"]],
      gone: null,
      kept: { holder: "a", owns: false, status: { stored: true, form: "text" } },
      reloaded: null,
      after: escape,
    });
  });

  test("waits while a doubt is armed, keeping the one proved copy across its retries, and is kept once the doubt ends", async () => {
    const t = await pumped();
    type(t, "saved\nmine\n");
    await debounce(t.p);
    const protectedKey = keyOf(t.id);
    pagehide(t.p, true);
    const first = t.p.copies.keepTextAsCopy(t.lifetime);
    const escapes = (): string[] => recoveryKeys().filter((k) => k.startsWith(PREFIX) && k !== protectedKey && stored(k)?.lineage !== undefined && parseCopyKey(k)!.gen === 1);
    const kept = escapes();
    const again = t.p.copies.keepTextAsCopy(t.lifetime);
    const retried = escapes();
    const waiting = { protectedKept: localStorage.getItem(protectedKey) !== null, holder: manager.holder(lock(t.id)), record: localStorage.getItem(SPENT + t.id) };
    pageshow(t.p, true);
    await settle(t.p);
    const last = t.p.copies.keepTextAsCopy(t.lifetime);
    await settle(t.p);

    expect({
      first,
      again,
      same: kept.length === 1 && retried.length === 1 && kept[0] === retried[0],
      waiting,
      last,
      escapes: escapes().length === 1 && escapes()[0] === kept[0],
      protectedGone: localStorage.getItem(protectedKey),
      owns: t.p.copies.ownsName(t.lifetime, t.id),
      record: localStorage.getItem(SPENT + t.id) !== null,
    }).toEqual({
      first: "waiting",
      again: "waiting",
      same: true,
      waiting: { protectedKept: true, holder: "a", record: null },
      last: "kept",
      escapes: true,
      protectedGone: null,
      owns: false,
      record: true,
    });
  });

  test("sets the names it held aside until the next load installs: none takes a number, is owned or is asked for again, and no other window takes one meanwhile", async () => {
    const allowed = { numbering: (): boolean => true };
    const t = await pumped(() => allowed.numbering());
    allowed.numbering = () => t.p.copies.numberingAllowed(t.lifetime);
    const F = t.id;
    type(t, "saved\nmine\n");
    await debounce(t.p);
    const result = t.p.copies.keepTextAsCopy(t.lifetime);
    await settle(t.p);
    // The tab's pump, bound to the replica until the next load installs, asks for F to push its run; another window asks for F too.
    let granted = 0;
    t.p.copies.wantName(t.lifetime, F, () => (granted += 1));
    holdName(manager, "w", lock(F));
    await settle(t.p);
    type(t, "saved\nmine\nmore\n");
    const r = t.hub.replica();
    const aside = {
      result,
      numbering: t.p.copies.numberingAllowed(t.lifetime),
      owns: t.p.copies.ownsName(t.lifetime, F),
      proves: t.p.copies.proveSpentHeld(t.lifetime, F, 2),
      asked: requestsFor(t.p, lock(F)),
      granted,
      suspended: t.p.copies.copyStatus(t.lifetime).suspended,
      holder: manager.holder(lock(F)),
      queue: t.p.replica.queueOf(r).map((u) => [u.client === F, u.seq]),
      held: r.heldInput !== null,
    };
    reload(t, "disk\n");
    await settle(t.p);

    expect({ aside, granted, holder: manager.holder(lock(F)) }).toEqual({
      aside: {
        result: "kept",
        numbering: false,
        owns: false,
        proves: false,
        asked: 1,
        granted: 0,
        suspended: false,
        holder: "a",
        queue: [[true, 1]],
        held: true,
      },
      granted: 0,
      holder: "w",
    });
  });

  test("sets aside with them the name of a lost id the tab took to prove its record, kept until the next load installs", async () => {
    const t = await pumped();
    const F = await loseToW(t);
    manager.kill("w");
    await settle(t.p);
    const took = { owns: t.p.copies.ownsName(t.lifetime, F), record: localStorage.getItem(SPENT + F) !== null };
    const result = t.p.copies.keepTextAsCopy(t.lifetime);
    holdName(manager, "w2", lock(F));
    await settle(t.p);
    const aside = { result, owns: t.p.copies.ownsName(t.lifetime, F), holder: manager.holder(lock(F)) };
    reload(t, "disk\n");
    await settle(t.p);

    expect({ took, aside, holder: manager.holder(lock(F)) }).toEqual({
      took: { owns: true, record: true },
      aside: { result: "kept", owns: false, holder: "a" },
      holder: "w2",
    });
  });
});

describe("a copy kept of the text a load replaces", () => {
  test("holds T with the replica's whole lineage and the lifetime's loss evidence, as the tab's own copies do", async () => {
    const t = await pumped();
    const F = await loseToW(t);
    t.p.copies.storeCopyNow(t.lifetime);
    const own = lastCopy();
    const retained = t.p.copies.retainCopy(tab(t.p));
    const value = retained === null ? null : stored(retained.key);

    expect({
      own: { lineage: own?.lineage, lost: lostIds(own) },
      retained: { kind: value?.kind, lock: value?.lock, text: value?.text, lineage: value?.lineage, lost: lostIds(value) },
      holder: manager.holder(lock(F)),
    }).toEqual({
      own: { lineage: [{ id: F, upTo: 1 }], lost: [F] },
      retained: { kind: "text", lock: false, text: "saved\none\n", lineage: [{ id: F, upTo: 1 }], lost: [F] },
      holder: "w",
    });
  });

  test("says its lineage is unknown where the ids alone would not fit", async () => {
    const t = await pumped();
    // The units a retained copy of `text` takes with `lineage`, its ids and time spelled at their real lengths.
    const unitsOf = (text: string, lineage: Lineage): number => {
      const id = "0".repeat(36);
      const path = copyPath(PATH);
      return copyUnits(copyKey(path, id, 1), encodeCopy({
        format: 2, kind: "text", ...path, id, history: id, gen: 1, preds: [], writtenAt: Date.now(), lock: false, lineage, unverifiedLost: [], text,
      }));
    };
    // A text whose copy fills the budget but for two units once its lineage reads unknown: each control character is stored escaped, six units for one byte.
    const room = RECOVERY_BUDGET_UNITS - 2 - unitsOf("", "unknown");
    const text = "\u0001".repeat(Math.floor(room / 6)) + "a".repeat(room % 6);
    t.hub.personWrite(text);
    t.p.flush();
    const lineage = t.p.replica.lineageOf(t.hub.replica());
    const retained = t.p.copies.retainCopy(tab(t.p));
    const value = retained === null ? null : stored(retained.key);

    expect({
      over: unitsOf(text, lineage) > RECOVERY_BUDGET_UNITS,
      lineage: lineage.map((e) => [e.id === t.id, e.upTo]),
      retained: { kind: value?.kind, lineage: value?.lineage, text: value?.text === text },
    }).toEqual({ over: true, lineage: [[true, 1]], retained: { kind: "text", lineage: "unknown", text: true } });
  });
});

describe("a lost id whose record a load made needless", () => {
  test("is given up at the load's commit even while its take waits, with the callers of the pump before, so the clean tab is not suspended and the next name is asked for", async () => {
    const t = await pumped();
    const F = await loseToW(t);
    // The pump of the replica the load replaces waits for F.
    let before = 0;
    t.p.copies.wantName(t.lifetime, F, () => (before += 1));
    await settle(t.p);
    const waited = { suspended: t.p.copies.copyStatus(t.lifetime).suspended, waiting: manager.waiting(lock(F)) };
    const hub = reload(t, "disk\n");
    const atCommit = { suspended: t.p.copies.copyStatus(t.lifetime).suspended, waiting: manager.waiting(lock(F)) };
    await settle(t.p);
    await debounce(t.p);
    const lineage = t.p.replica.lineageOf(hub.replica()).map((e) => e.id === F);
    const needed = t.p.copies.copyStatus(t.lifetime).needed;
    // The next name the tab's pump asks for is one its replica acts under: here a run to prove retired under a free id.
    hub.applyStep({ replica: { ...hub.replica(), retired: new Map([["Y-free", 1]]) }, viewChange: null, outcome: "retired" });
    let granted = 0;
    t.p.copies.wantName(t.lifetime, "Y-free", () => (granted += 1));
    await settle(t.p);
    manager.kill("w");
    await settle(t.p);

    expect({
      waited,
      atCommit,
      lineage,
      needed,
      next: { asked: requestsFor(t.p, lock("Y-free")), granted },
      before,
      holder: manager.holder(lock(F)),
    }).toEqual({
      waited: { suspended: true, waiting: 1 },
      atCommit: { suspended: false, waiting: 0 },
      lineage: [],
      needed: false,
      next: { asked: 1, granted: 1 },
      before: 0,
      holder: null,
    });
  });
});

describe("a load that threw away its allocator's queue over a copy storage will not remove", () => {
  /// A pumped tab whose first number is stored whole under its allocator's protected key, a key storage then refuses to remove, and whose spent record storage refuses while `refusing.on` holds.
  async function unremovable(): Promise<{ t: Pumped; F: string; K: string; refusing: { on: boolean }; attempts: () => number }> {
    const t = await pumped();
    type(t, "saved\nthrown away\n");
    await debounce(t.p);
    const F = t.id;
    const K = keyOf(F);
    watch.removeFault = (k) => k === K;
    const refusing = { on: true };
    let attempts = 0;
    watch.writeFault = (k) => {
      if (k !== SPENT + F) return undefined;
      attempts += 1;
      return refusing.on ? quota() : undefined;
    };
    return { t, F, K, refusing, attempts: () => attempts };
  }

  function record(F: string): number | null {
    return (JSON.parse(localStorage.getItem(SPENT + F) ?? "null") as { upTo: number } | null)?.upTo ?? null;
  }

  test("tries a refused spent record again every 30 s, keeping the allocator's hold, and the record stands after the lifetime ends", async () => {
    const { t, F, K, refusing, attempts } = await unremovable();
    reload(t, "disk\n", { upTo: 1 });
    await settle(t.p);
    const refused = { tried: attempts() > 0, record: record(F), kept: localStorage.getItem(K) !== null, holder: manager.holder(lock(F)) };
    refusing.on = false;
    vi.advanceTimersByTime(29_000);
    await settle(t.p);
    const early = record(F);
    vi.advanceTimersByTime(1_000);
    await settle(t.p);
    const proved = { record: record(F), holder: manager.holder(lock(F)) };
    t.p.harness.resetLayout([]);
    t.p.copies.endTabLifetime(t.lifetime);
    await settle(t.p);

    expect({ refused, early, proved, end: { record: record(F), kept: stored(K)?.kind, holder: manager.holder(lock(F)) } }).toEqual({
      refused: { tried: true, record: null, kept: true, holder: "a" },
      early: null,
      proved: { record: 1, holder: "a" },
      end: { record: 1, kept: "replica", holder: null },
    });
  });

  test("tries it again at the next write trigger", async () => {
    const { t, F, refusing } = await unremovable();
    const hub = reload(t, "disk\n", { upTo: 1 });
    await settle(t.p);
    const refused = record(F);
    refusing.on = false;
    hub.personWrite("disk\nnext\n");
    t.p.flush();
    await debounce(t.p);

    expect({ refused, record: record(F) }).toEqual({ refused: null, record: 1 });
  });

  test("makes a last try as the lifetime ends", async () => {
    const { t, F, refusing } = await unremovable();
    reload(t, "disk\n", { upTo: 1 });
    await settle(t.p);
    const refused = record(F);
    refusing.on = false;
    t.p.harness.resetLayout([]);
    t.p.copies.endTabLifetime(t.lifetime);
    const atEnd = record(F);
    await settle(t.p);

    expect({ refused, atEnd, holder: manager.holder(lock(F)) }).toEqual({ refused: null, atEnd: 1, holder: null });
  });

  test("committed under an armed doubt, proves the record once the doubt ends, where the copy written meanwhile goes with the clean tab", async () => {
    const { t, F, K, refusing } = await unremovable();
    refusing.on = false;
    pagehide(t.p, true);
    type(t, "saved\nthrown away\nin the doubt\n");
    t.p.copies.storeCopyNow(t.lifetime);
    const doubtKey = recoveryKeys().find((k) => k.startsWith(PREFIX) && parseCopyKey(k)!.gen !== null && stored(k)?.text === "saved\nthrown away\nin the doubt\n");
    const names = doubtKey === undefined ? false : ((stored(doubtKey)?.preds as Array<{ key: string }>) ?? []).some((x) => x.key === K);
    reload(t, "disk\n", { upTo: 2 });
    await settle(t.p);
    const inDoubt = { record: record(F), kept: localStorage.getItem(K) !== null };
    pageshow(t.p, true);
    await settle(t.p);

    expect({
      names,
      inDoubt,
      after: { record: record(F), kept: localStorage.getItem(K) !== null, doubtKey: doubtKey === undefined ? "none" : localStorage.getItem(doubtKey), holder: manager.holder(lock(F)) },
    }).toEqual({
      names: true,
      inDoubt: { record: null, kept: true },
      after: { record: 2, kept: true, doubtKey: null, holder: "a" },
    });
  });

  test("leaves the record unwritten while the tab's current copy names the key, and writes it once the tab is clean and that copy gone", async () => {
    const { t, F, K, refusing } = await unremovable();
    const hub = reload(t, "disk\n", { upTo: 1 });
    await settle(t.p);
    hub.personWrite("disk\nnext\n");
    t.p.flush();
    await debounce(t.p);
    const successor = lastCopy();
    const named = ((successor?.preds as Array<{ key: string }>) ?? []).some((x) => x.key === K);
    refusing.on = false;
    vi.advanceTimersByTime(30_000);
    await settle(t.p);
    const whileNamed = record(F);
    pushHead(t.p, hub);
    echoHead(t.p, hub);
    t.p.flush();
    await settle(t.p);

    expect({ named, whileNamed, clean: { needed: t.p.copies.copyStatus(t.lifetime).needed, record: record(F), kept: localStorage.getItem(K) !== null } }).toEqual({
      named: true,
      whileNamed: null,
      clean: { needed: false, record: 1, kept: true },
    });
  });
});

describe("an allocator minted in the middle of a load", () => {
  test("is answered again to every call until the tab's replica takes it, and only then is a newer one minted", async () => {
    const t = await pumped();
    const F2 = t.p.copies.freshAllocator(t.lifetime)!;
    const again = [t.p.copies.freshAllocator(t.lifetime), t.p.copies.freshAllocator(t.lifetime)];
    await settle(t.p);
    const unused = {
      again: again.map((id) => id === F2),
      copyId: t.p.copies.copyFieldsOf(t.lifetime).copyId === F2,
      asked: requestsFor(t.p, lock(F2)),
      copyLocks: t.p.locks.requests.filter((r) => r.name.startsWith("chan:copy:")).length,
      holder: manager.holder(lock(F2)),
    };
    t.hub.applyStep(t.p.replica.rekey(t.hub.replica(), F2));
    t.p.flush();
    const F3 = t.p.copies.freshAllocator(t.lifetime);

    expect({ unused, F3: F3 !== null && F3 !== F2 && F3 !== t.id, copyId: t.p.copies.copyFieldsOf(t.lifetime).copyId === F3 }).toEqual({
      unused: { again: [true, true], copyId: true, asked: 1, copyLocks: 2, holder: "a" },
      F3: true,
      copyId: true,
    });
  });
});

describe("a whole text written at the last number", () => {
  /// A pumped tab whose allocator has given out its last number, every one landed, with the hub asking the registry whether it may number and for a fresh allocator, as the tab layer's hubs do.
  async function atLastNumber(): Promise<Pumped> {
    const t = await pumped();
    const r = liveReplica(t.p, SAVED, t.id);
    const held = new Map(r.held);
    held.set(t.id, { minted: MAX_SEQ - 1, sentUpTo: MAX_SEQ - 1, landedUpTo: MAX_SEQ - 1, landedEpoch: EPOCH, inherited: false });
    const hub = t.host.bind("t1", { ...r, nextSeq: MAX_SEQ, held }, {
      numbering: () => t.p.copies.numberingAllowed(t.lifetime),
      freshClientId: () => t.p.copies.freshAllocator(t.lifetime),
    }, 2);
    t.p.flush();
    return { ...t, hub };
  }

  function built(t: Pumped, names: Record<string, string>): Array<[string, number, boolean]> {
    return t.p.replica.queueOf(t.hub.replica()).map((u) => [names[u.client] ?? u.client, u.seq, u.built]);
  }

  test("is refused with nothing changed while the fresh allocator's lock is still asked for, and is one built update under it once the page holds it", async () => {
    const t = await atLastNumber();
    const before = t.hub.replica();
    const first = t.hub.personBuiltWrite("restored\n");
    const F2 = t.p.copies.copyFieldsOf(t.lifetime).copyId!;
    const names = { [t.id]: "F1", [F2]: "F2" };
    const pending = {
      result: first, same: t.hub.replica() === before, text: t.hub.text(), heldInput: t.hub.replica().heldInput !== null,
      moved: F2 !== t.id, owns: t.p.copies.ownsName(t.lifetime, F2), numbering: t.p.copies.numberingAllowed(t.lifetime),
    };
    await settle(t.p);
    const granted = { owns: t.p.copies.ownsName(t.lifetime, F2), numbering: t.p.copies.numberingAllowed(t.lifetime) };
    const second = t.hub.personBuiltWrite("restored\n");

    expect({ pending, granted, second, text: t.hub.text(), client: names[t.hub.replica().clientId], queue: built(t, names), again: t.p.copies.copyFieldsOf(t.lifetime).copyId === F2 }).toEqual({
      pending: { result: "refused", same: true, text: SAVED, heldInput: false, moved: true, owns: false, numbering: false },
      granted: { owns: true, numbering: true },
      second: "applied",
      text: "restored\n",
      client: "F2",
      queue: [["F2", 1, true]],
      again: true,
    });
  });

  test("is one built update at once on a page without Web Locks, whose fresh allocator is its own as soon as it is minted", async () => {
    const p = await openPage(manager, "n", { locks: null });
    const host = replicaHost(p);
    p.harness.resetLayout([p.harness.fileTab({ id: "t1", path: PATH, content: SAVED, saved: SAVED })]);
    p.flush();
    await settle(p);
    const lifetime = tab(p).tabLifetimeId;
    const id = p.copies.copyFieldsOf(lifetime).copyId!;
    const r = liveReplica(p, SAVED, id);
    const held = new Map(r.held);
    held.set(id, { minted: MAX_SEQ - 1, sentUpTo: MAX_SEQ - 1, landedUpTo: MAX_SEQ - 1, landedEpoch: EPOCH, inherited: false });
    const hub = host.bind("t1", { ...r, nextSeq: MAX_SEQ, held }, {
      numbering: () => p.copies.numberingAllowed(lifetime),
      freshClientId: () => p.copies.freshAllocator(lifetime),
    });
    p.flush();

    expect(hub.personBuiltWrite("restored\n")).toBe("applied");
    const F2 = p.copies.copyFieldsOf(lifetime).copyId!;
    expect({ fresh: F2 !== id, client: hub.replica().clientId === F2, queue: p.replica.queueOf(hub.replica()).map((u) => [u.client === F2, u.seq, u.built]) }).toEqual({
      fresh: true, client: true, queue: [[true, 1, true]],
    });
  });
});

describe("a copy a load resumed under a claim", () => {
  /// The copy another page load left under "x": SAVED with one edit of its own, numbered x:1 and never confirmed.
  function queuedCopy(): ReplicaCopy {
    const r = loadReplica({
      workspaceWindow: true, draft: false, editableText: true, content: SAVED, authorityEpoch: EPOCH, authorityVersion: 1, mtimeNs: "100", maxEditableBytes: HUB_BUDGET,
    }, "x");
    return serializeForRecovery(applyLocalTransaction(r, ChangeSet.of({ from: 0, insert: "X" }, SAVED.length)).replica);
  }

  /// A pumped tab of PATH that resumed the copy of "x" under the claim's hold, as a load's sweep does, and stored its own copy at once; with `refused`, storage refuses every recovery copy but the claimed one. `lineage` is the copy's envelope lineage.
  async function resumed(refused: boolean, lineage: Lineage = [{ id: "x", upTo: 1 }]): Promise<{ t: Pumped; xKey: string; hub: Mirror }> {
    const t = await pumped();
    const copy = queuedCopy();
    const xKey = plantReplica({ path: PATH, id: "x", copy, lineage });
    if (refused) watch.writeFault = (key) => (key.startsWith(PREFIX) && key !== xKey ? quota() : undefined);
    const hold = await t.p.copies.pageLockManager()!.take(lock("x"), {}, { ifAvailable: true });
    const hub = t.host.bind("t1", t.p.replica.restoreFromRecovery(copy, t.id, lineage as { id: string; upTo: number }[]), {}, 2);
    t.p.copies.adoptClaimHold(t.lifetime, "x", hold!, { key: xKey, gen: 1, value: localStorage.getItem(xKey)!, unverifiedLost: [] });
    t.p.copies.storeCopyNow(t.lifetime);
    await settle(t.p);
    return { t, xKey, hub };
  }

  /// Whether a stored copy of PATH holds `text`, whole or as its text.
  function textStored(text: string): boolean {
    return recoveryKeys().some((k) => {
      const v = stored(k);
      if (v?.kind === "replica") return replicaText(restoreFromRecovery(v.copy as ReplicaCopy, "reader")) === text;
      return v?.text === text;
    });
  }

  test("keeps the claimed key through the lifetime's end while no copy of the tab's own was proved", async () => {
    const { t, xKey, hub } = await resumed(true);
    const status = t.p.copies.copyStatus(t.lifetime);
    const before = { text: hub.text(), stored: status.stored, failure: status.failure, kept: localStorage.getItem(xKey) !== null };
    t.p.harness.resetLayout([]);
    t.p.copies.endTabLifetime(t.lifetime);
    await settle(t.p);

    expect({ before, after: { kept: stored(xKey)?.kind, recovered: textStored("Xsaved\n"), holder: manager.holder(lock("x")) } }).toEqual({
      before: { text: "Xsaved\n", stored: false, failure: "quota", kept: true },
      after: { kept: "replica", recovered: true, holder: null },
    });
  });

  test("lets the claimed key go once a copy of the tab's own that names it is proved, and that copy keeps the text past the lifetime's end", async () => {
    const { t, xKey, hub } = await resumed(false);
    const own = lastCopy();
    const proved = {
      text: hub.text(),
      stored: t.p.copies.copyStatus(t.lifetime).stored,
      names: ((own?.preds as Array<{ key: string }> | undefined) ?? []).some((x) => x.key === xKey),
      xGone: localStorage.getItem(xKey) === null,
    };
    t.p.harness.resetLayout([]);
    t.p.copies.endTabLifetime(t.lifetime);
    await settle(t.p);

    expect({ proved, recovered: textStored("Xsaved\n") }).toEqual({
      proved: { text: "Xsaved\n", stored: true, names: true, xGone: true },
      recovered: true,
    });
  });

  /// The spent record stored for `id`, as the number it covers, with the windows that held `id`'s lock at each write of it.
  function spent(id: string): { upTo: number | null; writers: Array<string | null> } {
    return {
      upTo: (stored(SPENT + id) as { upTo: number } | null)?.upTo ?? null,
      writers: watch.ops.filter((o) => o.op === "set" && o.key === SPENT + id).map((o) => o.holder),
    };
  }

  test("takes the name of a run its lineage names above the queue under another id, and proves that run's record under it, with no pump asking", async () => {
    const { t } = await resumed(false, [{ id: "w", upTo: 2 }, { id: "x", upTo: 3 }]);

    expect({ w: spent("w"), asked: requestsFor(t.p, lock("w")), x: spent("x"), suspended: t.p.copies.copyStatus(t.lifetime).suspended }).toEqual({
      w: { upTo: 2, writers: ["a"] },
      asked: 1,
      // The claim's own id is held already: its record is the pump's to prove under that hold, not a name to take.
      x: { upTo: null, writers: [] },
      suspended: false,
    });
  });

  test("asks for no name whose stored record already covers the run, and waits, suspended, behind a window that holds one it needs", async () => {
    localStorage.setItem(SPENT + "w", JSON.stringify({ format: 2, id: "w", upTo: 2, writtenAt: Date.now() }));
    holdName(manager, "o", lock("z"));
    const { t } = await resumed(false, [{ id: "w", upTo: 2 }, { id: "x", upTo: 1 }, { id: "z", upTo: 4 }]);
    const waiting = { askedW: requestsFor(t.p, lock("w")), askedZ: requestsFor(t.p, lock("z")), z: spent("z").upTo, suspended: t.p.copies.copyStatus(t.lifetime).suspended };
    manager.kill("o");
    await settle(t.p);

    expect({ waiting, z: spent("z"), suspended: t.p.copies.copyStatus(t.lifetime).suspended }).toEqual({
      waiting: { askedW: 0, askedZ: 1, z: null, suspended: true },
      z: { upTo: 4, writers: ["a"] },
      suspended: false,
    });
  });

  /// A reload the person chose over the tab's text: a fresh replica of the file's text under a leased allocator, committed with the runs it threw away under other ids.
  function reloadOver(t: Pumped, inherited: { id: string; upTo: number }[]): Mirror {
    const lease = t.p.copies.leaseAllocator(t.lifetime);
    const hub = t.host.bind("t1", liveReplica(t.p, "disk\n", lease.id), {}, 3);
    t.p.tabs.setTabContent(tab(t.p), "disk\n");
    lease.commit(null, inherited);
    return hub;
  }

  /// Storage refuses every write of `id`'s spent record while `on` holds.
  function refuseRecord(id: string): { on: boolean } {
    const refusing = { on: true };
    watch.writeFault = (k) => (k === SPENT + id && refusing.on ? quota() : undefined);
    return refusing;
  }

  test("a reload that throws the resumed run away proves its record under the claim's hold as it commits, and only then lets the name go", async () => {
    const { t } = await resumed(false);
    const before = { x: spent("x").upTo, holder: manager.holder(lock("x")) };
    reloadOver(t, [{ id: "x", upTo: 1 }]);
    const atCommit = spent("x");
    await settle(t.p);

    expect({ before, atCommit, holder: manager.holder(lock("x")) }).toEqual({
      before: { x: null, holder: "a" },
      atCommit: { upTo: 1, writers: ["a"] },
      holder: null,
    });
  });

  test("a reload whose record of the thrown-away run storage refuses keeps the claim's name, tries the record again every 30 s, and lets the name go once it is proved", async () => {
    const { t } = await resumed(false);
    const refusing = refuseRecord("x");
    reloadOver(t, [{ id: "x", upTo: 1 }]);
    await settle(t.p);
    vi.advanceTimersByTime(29_999);
    await settle(t.p);
    const refused = { x: spent("x").upTo, holder: manager.holder(lock("x")), owns: t.p.copies.ownsName(t.lifetime, "x") };
    refusing.on = false;
    vi.advanceTimersByTime(1);
    await settle(t.p);

    expect({ refused, x: spent("x"), holder: manager.holder(lock("x")) }).toEqual({
      refused: { x: null, holder: "a", owns: true },
      x: { upTo: 1, writers: ["a"] },
      holder: null,
    });
  });

  test("a reload tries a refused record of the thrown-away run again at the tab's next write, before the 30 s are over", async () => {
    const { t } = await resumed(false);
    const refusing = refuseRecord("x");
    const hub = reloadOver(t, [{ id: "x", upTo: 1 }]);
    await settle(t.p);
    refusing.on = false;
    const untouched = spent("x").upTo;
    hub.personWrite("disk\nedited\n");
    t.p.flush();
    await debounce(t.p);

    expect({ untouched, x: spent("x"), holder: manager.holder(lock("x")) }).toEqual({ untouched: null, x: { upTo: 1, writers: ["a"] }, holder: null });
  });

  test("a reload keeps a name the tab took for an inherited run the same way: held while its record is refused, let go once it is proved", async () => {
    const t = await pumped();
    t.host.bind("t1", t.p.replica.restoreFromRecovery(queuedCopy(), t.id, [{ id: "x", upTo: 1 }]), {}, 2);
    t.p.copies.wantName(t.lifetime, "x", () => {});
    await settle(t.p);
    const taken = manager.holder(lock("x"));
    const refusing = refuseRecord("x");
    reloadOver(t, [{ id: "x", upTo: 1 }]);
    await settle(t.p);
    const refused = { x: spent("x").upTo, holder: manager.holder(lock("x")) };
    refusing.on = false;
    vi.advanceTimersByTime(30_000);
    await settle(t.p);

    expect({ taken, refused, x: spent("x"), holder: manager.holder(lock("x")) }).toEqual({
      taken: "a",
      refused: { x: null, holder: "a" },
      x: { upTo: 1, writers: ["a"] },
      holder: null,
    });
  });

  test("a reload records nothing for a thrown-away run whose name another window holds, and asks for no name", async () => {
    const t = await pumped();
    holdName(manager, "o", lock("x"));
    t.host.bind("t1", t.p.replica.restoreFromRecovery(queuedCopy(), t.id, [{ id: "x", upTo: 1 }]), {}, 2);
    reloadOver(t, [{ id: "x", upTo: 1 }]);
    await settle(t.p);
    vi.advanceTimersByTime(61_000);
    await settle(t.p);

    expect({ x: spent("x"), asked: requestsFor(t.p, lock("x")), holder: manager.holder(lock("x")) }).toEqual({ x: { upTo: null, writers: [] }, asked: 0, holder: "o" });
  });
});
