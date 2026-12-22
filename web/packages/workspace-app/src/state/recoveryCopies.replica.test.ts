// @vitest-environment jsdom
//
// The registry's copies of a pumped tab: what it stores of a replica, what a lost lock does to the replica, and the way out of a tab that waits on another window.
//
// A pumped tab's copy holds the replica whole, under the protected key of the allocator it numbers under, with the lineage of every id whose numbers its text may carry; the hub learns its revision is stored only from such a copy. A copy storage refuses whole, or a replica holding input it could not number, is stored as its text with the same lineage under the same key. A change of what the copy is made of that leaves the text as it is (a queue that lands) makes the copy stale until it is written again.
//
// A lost allocator keeps what it numbered under its own id: input held unnumbered is numbered under it, the replica moves to a fresh allocator, the lost id is distrusted, every copy carries the loss until the lost id's spent record is proved under its own lock, and the tab says it waits while another window holds that lock.
//
// Each tab here is bound to a hub made with the page's own mirror module, with no pump: the test plays the server's part through the engine. Each page is loaded through `openPage` over the one jsdom localStorage and one FakeLockManager, with fake timers for the 500 ms debounce.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import {
  closePages,
  copyPath,
  echoHead,
  holdName,
  liveReplica,
  openPage,
  pagehide,
  pageshow,
  pushHead,
  recoveryKeys,
  replicaHost,
  settle,
  SPENT,
  stored,
  watchStorage,
  type Page,
  type StorageWatch,
} from "../__tests__/recoveryHarness";
import { storedCopies } from "../__tests__/recoveryStorage";
import { copyKey, copyPathPrefix, parseCopyKey } from "./recoveryCodec";
import type { Mirror } from "./replica/mirror";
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
  return { p, hub, id, lifetime };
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

describe("keeping the text as a copy", () => {
  test("proves a text copy of its own with the whole lineage, proves the held allocator's record, removes the protected copy under its lock and lets the lock go", async () => {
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
      holder: manager.holder(lock(t.id)),
      owns: t.p.copies.ownsName(t.lifetime, t.id),
      after: recoveryKeys().filter((k) => k.startsWith(PREFIX)),
      status: { stored: t.p.copies.copyStatus(t.lifetime).stored, form: t.p.copies.copyStatus(t.lifetime).form },
    }).toEqual({
      result: "kept",
      escape: { count: 1, gen: 1, fresh: true, kind: "text", text: "saved\nmine\n", lineage: [{ id: t.id, upTo: 1 }], history: true, own: false },
      record: [["set", "a"]],
      removed: [["remove", "a"]],
      gone: null,
      holder: null,
      owns: false,
      after: escape,
      status: { stored: true, form: "text" },
    });
  });

  test("waits while a doubt is armed, keeping the one proved copy across its retries, and lets go once the doubt ends", async () => {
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
      holder: manager.holder(lock(t.id)),
      record: localStorage.getItem(SPENT + t.id) !== null,
    }).toEqual({
      first: "waiting",
      again: "waiting",
      same: true,
      waiting: { protectedKept: true, holder: "a", record: null },
      last: "kept",
      escapes: true,
      protectedGone: null,
      holder: null,
      record: true,
    });
  });
});
