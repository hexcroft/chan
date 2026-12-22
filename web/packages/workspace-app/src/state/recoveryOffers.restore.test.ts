// @vitest-environment jsdom
//
// Restore of an offered copy: one press at a time per tab; before the text goes in, every id of the copy's lineage that the tab's replica does not queue that far and no spent record covers gets its spent record proved under that id's lock, taken at once and given back; a record that cannot be proved refuses the Restore and keeps the offer; a pumped tab takes the text through the tab's own write, as one built update under its allocator counted as the person's, never under a close's barrier; an id the tab itself holds is proved under the tab's hold; a Restore disabled by an id another window holds is enabled once a spent record covers it; a press whose tab closed or changed, or whose page slept, while a lineage take waited writes no record under that take and applies nothing; a spent record that cannot be read covers nothing. A page without Web Locks never resumes a copy, restores it as a built update, and removes no protected copy.
//
// Each page is loaded through `openPage` (fresh module instances over the one jsdom localStorage and one FakeLockManager), with pumped loads on where a test needs a replica.

import { ChangeSet } from "@codemirror/state";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, holdName, openPage, pagehide, pageshow, plantReplica, plantText, settle, storageEvent, stored, watchStorage, type Page, type PageOptions } from "../__tests__/recoveryHarness";
import { L1 } from "../__tests__/replicaPump";
import type { FileResponse } from "../api/types";
import type { CopyOffer } from "./recoveryOffers.svelte";
import { applyLocalTransaction, loadReplica, serializeForRecovery } from "./replica/replica";
import type { ReplicaCopy } from "./replica/wire";
import type { FileTab } from "./tabs.svelte";

const PATH = "notes/a.md";
const DISK = "hello\n";
const CAP = 2_097_152;
const SPENT = "chan:recovery-spent:";

let manager: FakeLockManager;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
});

afterEach(() => {
  closePages();
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

function open(options: PageOptions = {}): Promise<Page> {
  return openPage(manager, "b", options);
}

/// A replica copy under `id` of DISK at version 1 of L1 with "X" typed at its start, not yet confirmed.
function queued(id: string): ReplicaCopy {
  let r = loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content: DISK, authorityEpoch: L1, authorityVersion: 1, mtimeNs: "2000", maxEditableBytes: CAP,
  }, id);
  r = applyLocalTransaction(r, ChangeSet.of({ from: 0, insert: "X" }, DISK.length)).replica;
  return serializeForRecovery(r);
}

function tab(p: Page, id = "t1"): FileTab {
  const t = p.harness.readTab(id);
  if (!t) throw new Error(`no tab ${id}`);
  return t;
}

function offers(p: Page, id = "t1"): readonly CopyOffer[] {
  return p.offers.copyOffers(tab(p, id).tabLifetimeId);
}

/// A loaded tab of PATH showing DISK, with no hub.
async function seat(p: Page): Promise<void> {
  p.harness.resetLayout([p.harness.fileTab({ id: "t1", path: PATH, content: DISK, saved: DISK, mode: "source" })]);
  await settle(p);
}

/// A tab of PATH opened and loaded through a pumped load of DISK.
async function seatPumped(p: Page): Promise<void> {
  p.harness.resetLayout([p.harness.fileTab({ id: "t1", path: PATH, content: "", saved: "", savedMtime: null, savedMtimeNs: null, loading: true, mode: "source" })]);
  await settle(p);
  const read: FileResponse = {
    path: PATH, content: DISK, mtime: 2, mtime_ns: "2000", authority_version: 1, authority_epoch: L1, writable: true, max_editable_bytes: CAP,
  };
  vi.spyOn(p.client.api, "readStream").mockResolvedValue(read);
  await p.tabs.reloadTabFromDisk("t1");
  await settle(p);
}

/// Plants a copy another window wrote after the load and tells the page, as its storage event does.
function arrives(p: Page, plant: () => string): string {
  const key = plant();
  storageEvent(p, key, null, localStorage.getItem(key));
  return key;
}

/// The person's Restore of `offer`, the text put in as the tab puts it: as the person's whole text (`keepTabText`), a pumped tab's as one built update.
function restore(p: Page, offer: CopyOffer) {
  return p.offers.restoreCopyOffer(tab(p).tabLifetimeId, offer, () => p.tabs.keepTabText(tab(p), offer.text) === "applied");
}

function name(id: string): string {
  return `chan:copy:${id}`;
}

function asks(p: Page, id: string): number {
  return p.locks.requests.filter((r) => r.name === name(id)).length;
}

function spentUpTo(id: string): number | null {
  const raw = localStorage.getItem(SPENT + id);
  return raw === null ? null : (JSON.parse(raw) as { upTo: number }).upTo;
}

/// The hub's queue as `client:seq`, built updates marked.
function queueOf(p: Page): string[] {
  const r = p.tabDocs.hubFor("t1")!.replica();
  return p.replica.queueOf(r).map((u) => `${u.client === r.clientId ? "F" : u.client}:${u.seq}${u.built ? ":built" : ""}`);
}

describe("Restore", () => {
  test("a second press while the first waits answers busy and asks for no name", async () => {
    plantText({ path: PATH, id: "x", keyGen: null, text: "theirs\n", lineage: [{ id: "a", upTo: 1 }] });
    const b = await open();
    let grant!: () => void;
    b.faults.late = { names: (n) => n === name("a"), until: new Promise<void>((resolve) => (grant = resolve)) };
    await seat(b);
    const offer = offers(b)[0]!;
    const first = restore(b, offer);
    await settle(b);
    const before = b.locks.requests.length;
    const second = await restore(b, offer);
    const asked = b.locks.requests.length - before;
    grant();
    const applied = await first;
    await settle(b);

    expect({ second, asked, applied, content: tab(b).content }).toEqual({ second: "busy", asked: 0, applied: "applied", content: "theirs\n" });
  });

  test("proves the spent record of each lineage id no record covers, under that id's lock, and takes no id a record covers", async () => {
    localStorage.setItem(SPENT + "c", JSON.stringify({ format: 2, id: "c", upTo: 1, writtenAt: Date.now() }));
    const watch = watchStorage(manager);
    plantText({ path: PATH, id: "x", keyGen: null, text: "theirs\n", lineage: [{ id: "a", upTo: 2 }, { id: "c", upTo: 1 }] });
    const b = await open();
    await seat(b);
    const answer = await restore(b, offers(b)[0]!);
    await settle(b);

    expect({
      answer,
      content: tab(b).content,
      records: { a: spentUpTo("a"), c: spentUpTo("c") },
      written: watch.ops.filter((o) => o.key === SPENT + "a").map((o) => [o.op, o.holder]),
      asked: { a: asks(b, "a"), c: asks(b, "c") },
      holder: manager.holder(name("a")),
    }).toEqual({
      answer: "applied",
      content: "theirs\n",
      records: { a: 2, c: 1 },
      written: [["set", "b"]],
      asked: { a: 1, c: 0 },
      holder: null,
    });
  });

  test("a record that cannot be proved refuses the Restore and keeps the offer and the tab's text", async () => {
    const watch = watchStorage(manager);
    watch.writeFault = (key) => (key === SPENT + "a" ? new DOMException("full", "QuotaExceededError") : undefined);
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs\n", lineage: [{ id: "a", upTo: 1 }] });
    const b = await open();
    await seat(b);
    const answer = await restore(b, offers(b)[0]!);
    await settle(b);

    expect({ answer, content: tab(b).content, offered: offers(b).map((o) => o.key), kept: stored(key)?.text, holder: manager.holder(name("a")) }).toEqual({
      answer: "refused", content: DISK, offered: [key], kept: "theirs\n", holder: null,
    });
  });

  test("into a pumped tab puts the text in as one built update under the tab's allocator", async () => {
    const b = await open({ sync: true });
    await seatPumped(b);
    arrives(b, () => plantText({ path: PATH, id: "l", keyGen: 1, text: "theirs\r\n" }));
    await settle(b);
    const answer = await restore(b, offers(b)[0]!);
    await settle(b);

    expect({ answer, text: b.tabDocs.hubFor("t1")!.text(), queue: queueOf(b) }).toEqual({ answer: "applied", text: "theirs\n", queue: ["F:1:built"] });
  });

  test("into a tab that resumed a copy takes no name its queue already carries, and proves the others", async () => {
    plantReplica({ path: PATH, id: "x", copy: queued("x"), lineage: [{ id: "x", upTo: 1 }] });
    const b = await open({ sync: true });
    await seatPumped(b);
    const resumed = queueOf(b);
    arrives(b, () => plantText({ path: PATH, id: "l", keyGen: 1, text: "theirs\n", lineage: [{ id: "a", upTo: 2 }, { id: "x", upTo: 1 }] }));
    await settle(b);
    const asked = asks(b, "x");
    const answer = await restore(b, offers(b)[0]!);
    await settle(b);

    expect({ resumed, answer, records: { a: spentUpTo("a"), x: spentUpTo("x") }, asked: asks(b, "x") - asked, queue: queueOf(b) }).toEqual({
      resumed: ["x:1"], answer: "applied", records: { a: 2, x: null }, asked: 0, queue: ["x:1", "F:1:built"],
    });
  });
});

describe("Restore into a pumped tab", () => {
  /// A copy another window left at PATH after the load whose text carries the edits of `a` through 1.
  async function offeredAfterLoad(p: Page): Promise<CopyOffer> {
    await seatPumped(p);
    arrives(p, () => plantText({ path: PATH, id: "l", keyGen: 1, text: "theirs\n", lineage: [{ id: "a", upTo: 1 }] }));
    await settle(p);
    return offers(p)[0]!;
  }

  test("puts the text in through the tab's own write once, after the spent records are proved, counted as the person's edit", async () => {
    const b = await open({ sync: true });
    const offer = await offeredAfterLoad(b);
    const lifetime = tab(b).tabLifetimeId;
    const before = b.copies.localEditRevision(lifetime);
    // The record of `a` as each call of the tab's write finds it.
    const calls: Array<number | null> = [];
    const answer = await b.offers.restoreCopyOffer(lifetime, offer, () => {
      calls.push(spentUpTo("a"));
      return b.tabs.keepTabText(tab(b), offer.text) === "applied";
    });
    await settle(b);

    expect({ answer, calls, counted: b.copies.localEditRevision(lifetime) - before, text: b.tabDocs.hubFor("t1")!.text(), queue: queueOf(b) }).toEqual({
      answer: "applied", calls: [1], counted: 1, text: "theirs\n", queue: ["F:1:built"],
    });
  });

  // Control: a close's barrier over the tab refuses Restore before the tab's write is called.
  test("is refused under a close's barrier over the tab before the tab's write is called, and keeps the offer", async () => {
    const b = await open({ sync: true });
    const offer = await offeredAfterLoad(b);
    const lifetime = tab(b).tabLifetimeId;
    // The page's own barrier module: `openPage` loaded a fresh module graph, whose tabs module imported this one.
    const barrier = await import("./closeBarrier.svelte");
    barrier.raiseCloseBarrier("op-close", { kind: "targets", lifetimes: new Set([lifetime]), panes: new Set() });
    let calls = 0;
    const answer = await b.offers.restoreCopyOffer(lifetime, offer, () => {
      calls += 1;
      return b.tabs.keepTabText(tab(b), offer.text) === "applied";
    });
    await settle(b);
    const seen = { answer, calls, text: b.tabDocs.hubFor("t1")!.text(), queue: queueOf(b), offered: offers(b).map((o) => o.key) };
    barrier.lowerCloseBarrier("op-close");

    expect(seen).toEqual({ answer: "refused", calls: 0, text: DISK, queue: [], offered: [offer.key] });
  });

  test("into a tab that resumed a copy proves a lineage id the tab holds under the tab's own hold, past what its queue carries", async () => {
    plantReplica({ path: PATH, id: "x", copy: queued("x"), lineage: [{ id: "x", upTo: 1 }] });
    const b = await open({ sync: true });
    await seatPumped(b);
    const resumed = queueOf(b);
    arrives(b, () => plantText({ path: PATH, id: "l", keyGen: 1, text: "theirs\n", lineage: [{ id: "x", upTo: 2 }] }));
    await settle(b);
    const offer = offers(b)[0]!;
    const asked = asks(b, "x");
    const answer = await restore(b, offer);
    await settle(b);

    expect({
      resumed,
      answer,
      record: spentUpTo("x"),
      asked: asks(b, "x") - asked,
      blocked: b.offers.offerBlocked(offer),
      holder: manager.holder(name("x")),
      queue: queueOf(b),
    }).toEqual({ resumed: ["x:1"], answer: "applied", record: 2, asked: 0, blocked: false, holder: "b", queue: ["x:1", "F:1:built"] });
  });
});

describe("a Restore another window's id disabled", () => {
  test("is enabled once a spent record covers what the copy carries of that id, while that window still holds it", async () => {
    holdName(manager, "w", name("a"));
    plantText({ path: PATH, id: "x", keyGen: 1, text: "theirs\n", lineage: [{ id: "a", upTo: 2 }] });
    const b = await open();
    await seat(b);
    const offer = offers(b)[0]!;
    const first = await restore(b, offer);
    const blocked = b.offers.offerBlocked(offer);
    // Window w proves the run of `a` spent, then stores a copy of its own at another path, which this page hears of.
    localStorage.setItem(SPENT + "a", JSON.stringify({ format: 2, id: "a", upTo: 2, writtenAt: Date.now() }));
    arrives(b, () => plantText({ path: "notes/other.md", id: "a", keyGen: null, text: "w's own\n" }));
    await settle(b);
    const enabled = !b.offers.offerBlocked(offer);
    const second = await restore(b, offer);
    await settle(b);

    expect({ first, blocked, enabled, second, content: tab(b).content, holder: manager.holder(name("a")) }).toEqual({
      first: "held", blocked: true, enabled: true, second: "applied", content: "theirs\n", holder: "w",
    });
  });
});

describe("a page without Web Locks", () => {
  test("never resumes a protected copy, restores it as a built update, and leaves its key", async () => {
    const key = plantReplica({ path: PATH, id: "x", copy: queued("x"), lineage: [{ id: "x", upTo: 1 }] });
    const b = await open({ sync: true, locks: null });
    await seatPumped(b);
    const loaded = { text: b.tabDocs.hubFor("t1")!.text(), queue: queueOf(b), offered: offers(b).map((o) => [o.text, o.writer]) };
    const answer = await restore(b, offers(b)[0]!);
    await settle(b);

    expect({ loaded, answer, queue: queueOf(b), text: b.tabDocs.hubFor("t1")!.text(), kept: localStorage.getItem(key) !== null }).toEqual({
      loaded: { text: DISK, queue: [], offered: [[`X${DISK}`, "unknown"]] },
      answer: "applied",
      queue: ["F:1:built"],
      text: `X${DISK}`,
      kept: true,
    });
  });
});

describe("a Restore whose lineage take waits", () => {
  /// Holds back this page's grant of `id`'s name until the returned step lets it go, as a browser that runs the grant's task late.
  function grantLate(p: Page, id: string): () => void {
    let letGo!: () => void;
    p.faults.late = { names: (n) => n === name(id), until: new Promise<void>((resolve) => (letGo = resolve)) };
    return letGo;
  }

  test.each([
    ["closes", "gone", async (b: Page): Promise<void> => void (await b.tabs.closeTab("pane-test", "t1", { force: true }))],
    ["takes the person's typing", "changed", async (b: Page): Promise<void> => void b.tabs.setTabContentByPerson(tab(b), "typed\n")],
  ] as const)("writes no spent record under the grant once its tab %s meanwhile, and lets the name go", async (_name, expected, meanwhile) => {
    plantText({ path: PATH, id: "x", keyGen: null, text: "theirs\n", lineage: [{ id: "a", upTo: 1 }] });
    const b = await open();
    const grant = grantLate(b, "a");
    await seat(b);
    const offer = offers(b)[0]!;
    const pressing = b.offers.restoreCopyOffer(tab(b).tabLifetimeId, offer, () => {
      const t = b.harness.readTab("t1");
      return t !== undefined && b.tabs.keepTabText(t, offer.text) === "applied";
    });
    await settle(b);
    const waiting = { asked: asks(b, "a"), record: spentUpTo("a") };
    await meanwhile(b);
    await settle(b);
    grant();
    const answer = await pressing;
    await settle(b);

    expect({ waiting, answer, record: spentUpTo("a"), holder: manager.holder(name("a")) }).toEqual({
      waiting: { asked: 1, record: null },
      answer: expected,
      record: null,
      holder: null,
    });
  });

  test("granted across a sleep answers doubt and writes no spent record under that grant", async () => {
    plantText({ path: PATH, id: "x", keyGen: null, text: "theirs\n", lineage: [{ id: "a", upTo: 1 }] });
    const b = await open();
    const grant = grantLate(b, "a");
    await seat(b);
    const offer = offers(b)[0]!;
    const pressing = restore(b, offer);
    await settle(b);
    const asked = asks(b, "a");
    pagehide(b, true);
    pageshow(b, true);
    await settle(b);
    const armed = b.copies.doubtArmed();
    grant();
    const answer = await pressing;
    await settle(b);

    expect({ asked, armed, answer, record: spentUpTo("a"), content: tab(b).content, holder: manager.holder(name("a")) }).toEqual({
      asked: 1, armed: false, answer: "doubt", record: null, content: DISK, holder: null,
    });
  });

  test("refused across a sleep answers doubt and disables nothing: the refusal is not acted on", async () => {
    holdName(manager, "w", name("a"));
    plantText({ path: PATH, id: "x", keyGen: null, text: "theirs\n", lineage: [{ id: "a", upTo: 1 }] });
    const b = await open();
    await seat(b);
    const offer = offers(b)[0]!;
    const pressing = restore(b, offer);
    // The page sleeps and wakes before the refusal of `a` reaches the press.
    pagehide(b, true);
    pageshow(b, true);
    const answer = await pressing;
    await settle(b);

    expect({ answer, blocked: b.offers.offerBlocked(offer), waiting: manager.waiting(name("a")), content: tab(b).content, offered: offers(b).map((o) => o.key) }).toEqual({
      answer: "doubt", blocked: false, waiting: 0, content: DISK, offered: [offer.key],
    });
  });
});

describe("a spent record that cannot be read", () => {
  test("covers nothing: Restore takes the id, cannot prove the record over it, refuses, and keeps the offer and the tab's text", async () => {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs\n", lineage: [{ id: "a", upTo: 1 }] });
    localStorage.setItem(SPENT + "a", "not a record");
    const b = await open();
    await seat(b);
    const answer = await restore(b, offers(b)[0]!);
    await settle(b);

    expect({ answer, asked: asks(b, "a"), content: tab(b).content, offered: offers(b).map((o) => o.key), record: localStorage.getItem(SPENT + "a"), holder: manager.holder(name("a")) }).toEqual({
      answer: "refused", asked: 1, content: DISK, offered: [key], record: "not a record", holder: null,
    });
  });
});
