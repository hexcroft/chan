// @vitest-environment jsdom
//
// What a pumped load does with the recovery copies a closed page left at its path, before its pump dials: a free full replica copy resumes into the load, with the copy's text and queue and a fresh allocator, and its first attach goes out under the copy's own id, which the tab keeps held until that run has gone; two loads of one path each take one copy, in the order they began; a copy another window holds never keeps a free one from a tab; a copy that is not a whole replica naming its own id with a lineage covering its queue is offered, never resumed; a copy held elsewhere that comes free soon after the load still resumes into the untouched tab. While a load runs, nothing else of the page claims its path's copies.
//
// Each page is loaded through `openPage` with pumped loads on (fresh module instances over the one jsdom localStorage and one FakeLockManager, the page's own socket doubles). A copy another load left is planted as that load wrote it, with its id's lock held by a window of the fake while that writer lives.

import { ChangeSet } from "@codemirror/state";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import {
  closePages,
  holdName,
  openPage,
  plantReplica,
  plantText,
  settle,
  storageEvent,
  stored,
  watchStorage,
  type Page,
} from "../__tests__/recoveryHarness";
import { hello, L1, snapshot } from "../__tests__/replicaPump";
import type { FileResponse } from "../api/types";
import { copyKey } from "./recoveryCodec";
import type { CopyOffer } from "./recoveryOffers.svelte";
import { applyLocalTransaction, loadReplica, serializeForRecovery } from "./replica/replica";
import type { ReplicaCopy } from "./replica/wire";
import type { FileTab } from "./tabs.svelte";

const PATH = "notes/a.md";
const DISK = "hello\n";
const CAP = 2_097_152;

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

/// A replica copy under `id` of DISK as the server holds it at version 1 of L1, with `insert` typed at its start and not yet confirmed: its queue holds `id`:1.
function queued(id: string, insert = "X"): ReplicaCopy {
  let r = loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content: DISK, authorityEpoch: L1, authorityVersion: 1, mtimeNs: "2000", maxEditableBytes: CAP,
  }, id);
  r = applyLocalTransaction(r, ChangeSet.of({ from: 0, insert }, DISK.length)).replica;
  return serializeForRecovery(r);
}

/// Plants `queued(id, insert)` under `id`'s protected key at PATH with a lineage covering its queue.
function plantQueued(id: string, insert = "X", writtenAt = Date.now()): string {
  return plantReplica({ path: PATH, id, copy: queued(id, insert), lineage: [{ id, upTo: 1 }], writtenAt });
}

function pumped(id = "b"): Promise<Page> {
  return openPage(manager, id, { sync: true });
}

/// A tab of PATH that is opening, as an open makes one: nothing read yet.
function openingTab(p: Page, id: string): FileTab {
  return p.harness.fileTab({ id, path: PATH, content: "", saved: "", savedMtime: null, savedMtimeNs: null, loading: true, mode: "source" });
}

/// A tab of PATH that shows DISK, loaded before replica sync was on.
function loadedTab(p: Page, id: string): FileTab {
  return p.harness.fileTab({ id, path: PATH, content: DISK, saved: DISK, mode: "source" });
}

function tab(p: Page, id = "t1"): FileTab {
  const t = p.harness.readTab(id);
  if (!t) throw new Error(`no tab ${id}`);
  return t;
}

function offers(p: Page, id = "t1"): readonly CopyOffer[] {
  return p.offers.copyOffers(tab(p, id).tabLifetimeId);
}

function offered(p: Page, id = "t1"): string[] {
  return offers(p, id).map((o) => o.text);
}

function answer(content: string): FileResponse {
  return {
    path: PATH, content, mtime: 2, mtime_ns: "2000", authority_version: 1, authority_epoch: L1, writable: true, max_editable_bytes: CAP,
  };
}

/// Loads tab `id` from a read that answers DISK.
async function load(p: Page, id = "t1"): Promise<void> {
  vi.spyOn(p.client.api, "readStream").mockResolvedValue(answer(DISK));
  await p.tabs.reloadTabFromDisk(id);
  await settle(p);
}

/// A read of DISK that answers only when let go.
function slowRead(): { read: Promise<FileResponse>; release: () => void } {
  let release!: () => void;
  const read = new Promise<FileResponse>((resolve) => (release = () => resolve(answer(DISK))));
  return { read, release };
}

/// What tab `id`'s hub holds: its text, its queue as `client:seq`, and whether its allocator is the lifetime's copy id, numbering from 1.
function hubOf(p: Page, id = "t1") {
  const hub = p.tabDocs.hubFor(id)!;
  const r = hub.replica();
  const copyId = p.copies.copyFieldsOf(tab(p, id).tabLifetimeId).copyId;
  return {
    text: hub.text(),
    queue: p.replica.queueOf(r).map((u) => `${u.client}:${u.seq}`),
    allocatorIsCopyId: r.clientId === copyId,
    nextSeq: r.nextSeq,
  };
}

/// What tab `id`'s hub shows and queues.
function contents(p: Page, id = "t1") {
  const hub = p.tabDocs.hubFor(id)!;
  return { text: hub.text(), queue: p.replica.queueOf(hub.replica()).map((u) => `${u.client}:${u.seq}`) };
}

/// A hub that resumed nothing: the file's text, nothing queued.
const NOT_RESUMED = { text: DISK, queue: [] };

/// The `client` of every document socket the page opened, in order.
function attaches(p: Page): Array<string | null> {
  return p.sync!.docSockets.map((s) => s.param("client"));
}

function name(id: string): string {
  return `chan:copy:${id}`;
}

/// How many lock requests the page made for `id`'s name.
function asks(p: Page, id: string): number {
  return p.locks.requests.filter((r) => r.name === name(id)).length;
}

describe("the sweep at a pumped load", () => {
  test("a free queued replica copy resumes into the load: its text and queue, a fresh allocator, the first attach under its id, no offer", async () => {
    plantQueued("x");
    const b = await pumped();
    b.harness.resetLayout([openingTab(b, "t1")]);
    await settle(b);
    await load(b);

    expect({ hub: hubOf(b), offers: offers(b), attaches: attaches(b), holder: manager.holder(name("x")) }).toEqual({
      hub: { text: `X${DISK}`, queue: ["x:1"], allocatorIsCopyId: true, nextSeq: 1 },
      offers: [],
      attaches: ["x"],
      holder: "b",
    });
  });

  test("a reload of a tab whose claim on the copy is kept resumes it, asking for its id once", async () => {
    const key = plantQueued("x");
    const b = await pumped();
    b.harness.resetLayout([loadedTab(b, "t1")]);
    await settle(b);
    const before = offers(b).map((o) => o.key);
    await load(b);

    expect({ before, hub: hubOf(b), offers: offers(b), asked: asks(b, "x"), holder: manager.holder(name("x")) }).toEqual({
      before: [key],
      hub: { text: `X${DISK}`, queue: ["x:1"], allocatorIsCopyId: true, nextSeq: 1 },
      offers: [],
      asked: 1,
      holder: "b",
    });
  });

  test("two loads of one path take one copy each in the order they began: the first, whose read ends last, takes the newer", async () => {
    plantQueued("o", "O", Date.now() - 1_000);
    plantQueued("n", "N", Date.now());
    const b = await pumped();
    b.harness.resetLayout([openingTab(b, "t1"), openingTab(b, "t2")]);
    await settle(b);
    const slow = slowRead();
    vi.spyOn(b.client.api, "readStream").mockImplementationOnce(() => slow.read).mockImplementationOnce(async () => answer(DISK));
    const first = b.tabs.reloadTabFromDisk("t1");
    await settle(b);
    await b.tabs.reloadTabFromDisk("t2");
    await settle(b);
    const t2 = hubOf(b, "t2");
    slow.release();
    await first;
    await settle(b);

    expect({ t1: hubOf(b, "t1"), t2, offers: [offers(b, "t1"), offers(b, "t2")] }).toEqual({
      t1: { text: `N${DISK}`, queue: ["n:1"], allocatorIsCopyId: true, nextSeq: 1 },
      t2: { text: `O${DISK}`, queue: ["o:1"], allocatorIsCopyId: true, nextSeq: 1 },
      offers: [[], []],
    });
  });

  test("a newer copy another window holds does not keep the free older one from the load", async () => {
    plantQueued("o", "O", Date.now() - 1_000);
    plantQueued("n", "N", Date.now());
    holdName(manager, "w", name("n"));
    const b = await pumped();
    b.harness.resetLayout([openingTab(b, "t1")]);
    await settle(b);
    await load(b);

    expect({ hub: hubOf(b), holders: [manager.holder(name("o")), manager.holder(name("n"))] }).toEqual({
      hub: { text: `O${DISK}`, queue: ["o:1"], allocatorIsCopyId: true, nextSeq: 1 },
      holders: ["b", "w"],
    });
  });

  test("a held newer copy is not a tab's own offer over a free older one: a tab that arrives later takes the held one over", async () => {
    plantText({ path: PATH, id: "o", keyGen: null, text: "older\n", writtenAt: Date.now() - 1_000 });
    plantText({ path: PATH, id: "n", keyGen: null, text: "newer\n", writtenAt: Date.now() });
    holdName(manager, "w", name("n"));
    const b = await pumped();
    b.harness.resetLayout([openingTab(b, "t1"), openingTab(b, "t2")]);
    await settle(b);
    await load(b, "t1");
    const alone = offered(b, "t1");
    await load(b, "t2");
    manager.kill("w");
    await settle(b);

    expect({ alone, t1: offered(b, "t1"), t2: offered(b, "t2") }).toEqual({ alone: ["older\n"], t1: ["older\n"], t2: ["newer\n"] });
  });

  test("a newer free text copy kept in place of a full one does not displace an older free full replica copy", async () => {
    plantQueued("r", "R", Date.now() - 1_000);
    plantText({ path: PATH, id: "q", keyGen: null, text: `Q${DISK}`, lineage: [{ id: "q", upTo: 1 }], writtenAt: Date.now() });
    const b = await pumped();
    b.harness.resetLayout([openingTab(b, "t1")]);
    await settle(b);
    await load(b);

    expect({ hub: hubOf(b), offered: offered(b) }).toEqual({
      hub: { text: `R${DISK}`, queue: ["r:1"], allocatorIsCopyId: true, nextSeq: 1 },
      offered: [`Q${DISK}`],
    });
  });

  // Control: the codec reads a replica copy that numbers under an id other than its key's as one it cannot check, so that copy is offered behind the confirmation; no copy read as valid numbers under another id.
  test("a copy whose replica numbers under another id, or whose lineage does not cover its queue, is offered and never resumed", async () => {
    const mismatch = copyKey({ root: "/w", draft: false, part: PATH }, "m", null);
    plantReplica({ path: PATH, id: "m", copy: queued("y", "M"), lineage: [{ id: "y", upTo: 1 }], writtenAt: Date.now() - 1_000 });
    plantReplica({ path: PATH, id: "s", copy: queued("s", "S"), lineage: [], writtenAt: Date.now() });
    const b = await pumped();
    b.harness.resetLayout([openingTab(b, "t1")]);
    await settle(b);
    await load(b);

    expect({ hub: contents(b), offered: offers(b).map((o) => [o.text, o.source]), mismatchKept: stored(mismatch) !== null }).toEqual({
      hub: NOT_RESUMED,
      offered: [[`S${DISK}`, "claim"], [DISK, "unchecked"]],
      mismatchKept: true,
    });
  });

  test("a copy that came free while the path's load read is the load's: the page's other tab of the path does not claim it", async () => {
    const b = await pumped();
    b.harness.resetLayout([loadedTab(b, "t0"), openingTab(b, "t1")]);
    await settle(b);
    const slow = slowRead();
    vi.spyOn(b.client.api, "readStream").mockImplementationOnce(() => slow.read);
    const loading = b.tabs.reloadTabFromDisk("t1");
    await settle(b);
    const key = plantQueued("x");
    storageEvent(b, key, null, localStorage.getItem(key));
    tab(b, "t0").saved = DISK;
    await settle(b);
    const during = { asked: asks(b, "x"), t0: offered(b, "t0") };
    slow.release();
    await loading;
    await settle(b);

    expect({ during, hub: hubOf(b, "t1"), t0: offered(b, "t0"), asked: asks(b, "x") }).toEqual({
      during: { asked: 0, t0: [] },
      hub: { text: `X${DISK}`, queue: ["x:1"], allocatorIsCopyId: true, nextSeq: 1 },
      t0: [],
      asked: 1,
    });
  });

  // Save here's reload takes a verifying slot through `loadTabContent`; the slot is driven directly here, so the sweep's answer to it is read without a Save here around it.
  test("a load that verifies a Save here resumes nothing: its copy is offered once the tab has loaded", async () => {
    plantQueued("x");
    const b = await pumped();
    b.harness.resetLayout([openingTab(b, "t1")]);
    await settle(b);
    const t = tab(b);
    const resumes: string[] = [];
    const slot = b.offers.beginLoadSlot(t.id, t.tabLifetimeId, 1, PATH, { verify: true });
    const end = await b.offers.sweepAtInstall({
      slot,
      loaded: DISK,
      current: () => true,
      resume: (_copy, envelope) => {
        resumes.push(envelope.id);
        return "resumed";
      },
    });
    t.content = DISK;
    t.saved = DISK;
    t.loading = false;
    b.offers.endLoadSlot(slot);
    await settle(b);

    expect({ end, resumes, offered: offered(b) }).toEqual({ end: "offered", resumes: [], offered: [`X${DISK}`] });
  });

  // Control: as above.
  test("another load of the path holds no copy for a load that verifies a Save here: it resumes the newest itself", async () => {
    plantQueued("o", "O", Date.now() - 1_000);
    plantQueued("n", "N", Date.now());
    const b = await pumped();
    b.harness.resetLayout([openingTab(b, "t1"), openingTab(b, "t2")]);
    await settle(b);
    const t = tab(b, "t1");
    const slot = b.offers.beginLoadSlot(t.id, t.tabLifetimeId, 1, PATH, { verify: true });
    await load(b, "t2");
    const t2 = contents(b, "t2");
    b.offers.endLoadSlot(slot);
    await settle(b);

    expect({ t2, offered: offered(b, "t2"), holders: [manager.holder(name("n")), manager.holder(name("o"))] }).toEqual({
      t2: { text: `N${DISK}`, queue: ["n:1"] }, offered: [`O${DISK}`], holders: ["b", "b"],
    });
  });

  // Control: neither entry is a full replica copy, at the base or now.
  test("an earlier release's entry and a text copy are offered after the load, never resumed", async () => {
    localStorage.setItem(`chan:editor-buffer:/w:${PATH}`, JSON.stringify({ content: "legacy\n", updatedAt: 1, path: PATH, sessionId: "gone" }));
    plantText({ path: PATH, id: "a", keyGen: null, text: "kept text\n" });
    const b = await pumped();
    b.harness.resetLayout([openingTab(b, "t1")]);
    await settle(b);
    await load(b);
    const buffer = await import("./editorBuffer");
    let legacy: string | null = null;
    const stop = buffer.watchRecoveryOffer(PATH, PATH, tab(b).saved!, (offer) => {
      legacy = offer?.buffer.content ?? null;
    });
    await settle(b);
    stop();

    expect({ hub: contents(b), offered: offered(b), legacy }).toEqual({ hub: NOT_RESUMED, offered: ["kept text\n"], legacy: "legacy\n" });
  });
});

describe("the resumed copy's id", () => {
  test("stays held until its run has landed and the attachment moved off it; its key goes only after the tab's own copy names it and is proved", async () => {
    const watch = watchStorage(manager);
    const xKey = plantQueued("x");
    const b = await pumped();
    b.harness.resetLayout([openingTab(b, "t1")]);
    await settle(b);
    await load(b);
    const writes = watch.ops.filter((o) => o.op === "set" && o.key !== xKey && o.key.startsWith("chan:recovery:"));
    const own = writes[0]?.key ?? "";
    const ownWrite = watch.ops.findIndex((o) => o.op === "set" && o.key === own);
    const removed = watch.ops.findIndex((o) => o.op === "remove" && o.key === xKey);
    const successor = JSON.parse(writes[0]?.value ?? "{}") as { preds?: Array<{ key: string; gen: number }> };
    const resumed = { holder: manager.holder(name("x")), xKept: localStorage.getItem(xKey) !== null };
    const s = b.sync!.goLive(b.sync!.lastDocSocket());
    await settle(b);
    // One request for the id, the sweep's: the pump attaches and pushes under the hold the tab kept, never a second take.
    const pushed = { holder: manager.holder(name("x")), asked: asks(b, "x"), client: s.pushes().at(-1)?.updates.map((u) => `${u.clientID}:${u.seq}`) ?? [] };
    if (s.pushes().length > 0) b.sync!.land(s);
    await settle(b);
    const allocator = b.copies.copyFieldsOf(tab(b).tabLifetimeId).copyId;

    expect({
      order: ownWrite >= 0 && removed > ownWrite,
      names: successor.preds?.some((p) => p.key === xKey && p.gen === 1),
      resumed,
      pushed,
      landed: { holder: manager.holder(name("x")), attach: attaches(b).at(-1) },
    }).toEqual({
      order: true,
      names: true,
      resumed: { holder: "b", xKept: false },
      pushed: { holder: "b", asked: 1, client: ["x:1"] },
      landed: { holder: null, attach: allocator },
    });
  });
});

describe("a resumed copy that carries a loss", () => {
  test("distrusts the run its writer lost: the spent record is proved under the claim's hold and the first attach asks for a snapshot", async () => {
    plantReplica({ path: PATH, id: "x", copy: queued("x"), lineage: [{ id: "x", upTo: 1 }], unverifiedLost: [{ id: "x", key: null, gen: null }] });
    const b = await pumped();
    b.harness.resetLayout([openingTab(b, "t1")]);
    await settle(b);
    await load(b);
    const r = b.tabDocs.hubFor("t1")!.replica();
    const spent = localStorage.getItem("chan:recovery-spent:x");

    expect({
      queue: contents(b).queue,
      distrusted: [...r.distrusted],
      spent: spent === null ? null : (JSON.parse(spent) as { upTo: number }).upTo,
      attach: b.sync!.docSockets.map((s) => [s.param("client"), s.param("snapshot")]),
      holder: manager.holder(name("x")),
    }).toEqual({ queue: ["x:1"], distrusted: ["x"], spent: 1, attach: [["x", "1"]], holder: "b" });
  });
});

describe("a copy another window held at the load", () => {
  const TIMERS = { toFake: ["Date", "setTimeout", "clearTimeout", "setInterval", "clearInterval"] as const };

  async function heldAtLoad(): Promise<Page> {
    vi.useFakeTimers({ toFake: [...TIMERS.toFake] });
    plantQueued("x");
    holdName(manager, "w", name("x"));
    const b = await pumped();
    b.harness.resetLayout([openingTab(b, "t1")]);
    await settle(b);
    await load(b);
    b.sync!.goLive(b.sync!.lastDocSocket());
    await settle(b);
    return b;
  }

  test("resumes into the untouched tab when its window goes two seconds after the load, attaching anew under the copy's id", async () => {
    const b = await heldAtLoad();
    const before = { hub: contents(b), offers: offers(b).length };
    vi.advanceTimersByTime(2_000);
    manager.kill("w");
    await settle(b);

    expect({ before, after: hubOf(b), offers: offers(b), attach: attaches(b).at(-1), sockets: attaches(b).length, holder: manager.holder(name("x")) }).toEqual({
      before: { hub: NOT_RESUMED, offers: 0 },
      after: { text: `X${DISK}`, queue: ["x:1"], allocatorIsCopyId: true, nextSeq: 1 },
      offers: [],
      attach: "x",
      sockets: 2,
      holder: "b",
    });
  });

  // Controls: the base offers such a copy whenever it comes free.
  test("is only offered when its window goes more than ten seconds after the load", async () => {
    const b = await heldAtLoad();
    vi.advanceTimersByTime(10_001);
    manager.kill("w");
    await settle(b);

    expect({ hub: contents(b), offered: offered(b) }).toEqual({ hub: NOT_RESUMED, offered: [`X${DISK}`] });
  });

  test("is only offered once the person typed in the tab", async () => {
    const b = await heldAtLoad();
    b.tabs.setTabContentByPerson(tab(b), `typed ${DISK}`);
    await settle(b);
    manager.kill("w");
    await settle(b);

    expect({ text: b.tabDocs.hubFor("t1")!.text(), offered: offered(b) }).toEqual({ text: `typed ${DISK}`, offered: [`X${DISK}`] });
  });

  // Control: the person's edit counted by the tab's editor is all that changed; the hub numbered nothing, so only that count keeps the copy out.
  test("is only offered once the tab counted an edit of the person's that numbered nothing", async () => {
    const b = await heldAtLoad();
    b.tabs.noteLocalEdit("t1");
    await settle(b);
    const numbered = b.replica.lineageOf(b.tabDocs.hubFor("t1")!.replica()).length;
    manager.kill("w");
    await settle(b);

    expect({ numbered, hub: contents(b), offered: offered(b) }).toEqual({ numbered: 0, hub: NOT_RESUMED, offered: [`X${DISK}`] });
  });

  test("is only offered when its window goes after a close captured the tab", async () => {
    const b = await heldAtLoad();
    // The page's own barrier module: `openPage` loaded a fresh module graph, whose tabs module imported this one.
    const barrier = await import("./closeBarrier.svelte");
    barrier.raiseCloseBarrier("op-close", { kind: "targets", lifetimes: new Set([tab(b).tabLifetimeId]), panes: new Set() });
    vi.advanceTimersByTime(2_000);
    manager.kill("w");
    await settle(b);
    const seen = { hub: contents(b), offered: offered(b), content: tab(b).content };
    barrier.lowerCloseBarrier("op-close");

    expect(seen).toEqual({ hub: NOT_RESUMED, offered: [`X${DISK}`], content: DISK });
  });

  test("is only offered when its window goes after a close discarded the tab's copies", async () => {
    const b = await heldAtLoad();
    const lifetime = tab(b).tabLifetimeId;
    // The close froze the page for its operation and committed the discard; its barrier covers nothing here, so the discard's fence alone holds the tab.
    b.copies.registerCloseBarrier({ frozenFor: () => ({ operationId: "op-close", documentId: "doc" }), covers: () => false });
    const commit = b.copies.commitDiscard("op-close", "doc", b.copies.documentEditRevision(), b.copies.prepareDiscard("op-close", [lifetime]));
    vi.advanceTimersByTime(2_000);
    manager.kill("w");
    await settle(b);

    expect({ aborted: commit.aborted, fenced: b.copies.isWriteFenced(lifetime), hub: contents(b), offered: offered(b) }).toEqual({
      aborted: null,
      fenced: true,
      hub: NOT_RESUMED,
      offered: [`X${DISK}`],
    });
  });

  test("is only offered while the tab asks a question", async () => {
    vi.useFakeTimers({ toFake: [...TIMERS.toFake] });
    plantQueued("x");
    holdName(manager, "w", name("x"));
    const b = await pumped();
    b.harness.resetLayout([openingTab(b, "t1")]);
    await settle(b);
    await load(b);
    b.sync!.lastDocSocket().deliver(hello());
    await settle(b);
    const hub = b.tabDocs.hubFor("t1")!;
    // The answer to the load's first attach differs from the text a check expects, so the tab asks which to keep.
    hub.applyStep(b.replica.askAgainst(hub.replica(), snapshot("theirs\n", 2, "gap", 0) as never, DISK));
    await settle(b);
    const asking = hub.replica().question !== null;
    manager.kill("w");
    await settle(b);

    expect({ asking, queue: b.replica.queueOf(hub.replica()).length, offered: offered(b) }).toEqual({ asking: true, queue: 0, offered: [`X${DISK}`] });
  });
});

describe("a grant while the load still runs", () => {
  const TIMERS = { toFake: ["Date", "setTimeout", "clearTimeout", "setInterval", "clearInterval"] as const };

  /// Holds back this page's grant of `id`'s name until the returned step lets it go, as a browser that runs the grant's task late.
  function grantLate(p: Page, id: string): () => void {
    let letGo!: () => void;
    p.faults.late = { names: (n) => n === name(id), until: new Promise<void>((resolve) => (letGo = resolve)) };
    return letGo;
  }

  test("of a copy refused at the sweep, coming while the tab still loads, resumes it once the load ends", async () => {
    vi.useFakeTimers({ toFake: [...TIMERS.toFake] });
    plantQueued("x");
    holdName(manager, "w", name("x"));
    // A free protected text copy whose grant comes late: the sweep waits on it.
    plantText({ path: PATH, id: "y", keyGen: null, text: "other\n" });
    const b = await pumped();
    const letGo = grantLate(b, "y");
    b.harness.resetLayout([openingTab(b, "t1")]);
    await settle(b);
    vi.spyOn(b.client.api, "readStream").mockResolvedValue(answer(DISK));
    const loading = b.tabs.reloadTabFromDisk("t1");
    await settle(b);
    const during = { loading: tab(b).loading, sockets: attaches(b).length };
    manager.kill("w");
    await settle(b);
    letGo();
    await loading;
    await settle(b);

    expect({ during, hub: contents(b), offered: offered(b), holder: manager.holder(name("x")) }).toEqual({
      during: { loading: true, sockets: 0 },
      hub: { text: `X${DISK}`, queue: ["x:1"] },
      offered: ["other\n"],
      holder: "b",
    });
  });

  test("of a copy the tab waited for, coming while the sweep waits on another name, keeps its hold and resumes it once the load ends", async () => {
    vi.useFakeTimers({ toFake: [...TIMERS.toFake] });
    plantQueued("x");
    holdName(manager, "w", name("x"));
    const b = await pumped();
    b.harness.resetLayout([loadedTab(b, "t1")]);
    await settle(b);
    const waiting = manager.waiting(name("x"));
    // Stored with no event: the reload's sweep is the first to ask for it, and its grant comes late.
    plantText({ path: PATH, id: "y", keyGen: null, text: "other\n" });
    const letGo = grantLate(b, "y");
    vi.spyOn(b.client.api, "readStream").mockResolvedValue(answer(DISK));
    const loading = b.tabs.reloadTabFromDisk("t1");
    await settle(b);
    manager.kill("w");
    await settle(b);
    const midSweep = { loading: tab(b).loading, holder: manager.holder(name("x")) };
    letGo();
    await loading;
    await settle(b);

    expect({ waiting, midSweep, hub: contents(b), offered: offered(b), asked: asks(b, "x") }).toEqual({
      waiting: 1,
      midSweep: { loading: true, holder: "b" },
      hub: { text: `X${DISK}`, queue: ["x:1"] },
      offered: ["other\n"],
      asked: 2,
    });
  });

  test("of a copy that cannot resume, coming while its tab reloads, keeps the copy's lock with the page until the tab shows the load's text", async () => {
    vi.useFakeTimers({ toFake: [...TIMERS.toFake] });
    plantText({ path: PATH, id: "x", keyGen: null, text: "theirs\n" });
    holdName(manager, "w", name("x"));
    const b = await pumped();
    b.harness.resetLayout([loadedTab(b, "t1")]);
    await settle(b);
    const slow = slowRead();
    vi.spyOn(b.client.api, "readStream").mockImplementationOnce(() => slow.read);
    const loading = b.tabs.reloadTabFromDisk("t1");
    await settle(b);
    manager.kill("w");
    await settle(b);
    const midLoad = { loading: tab(b).loading, holder: manager.holder(name("x")) };
    slow.release();
    await loading;
    await settle(b);

    expect({ midLoad, offered: offered(b), holder: manager.holder(name("x")), asked: asks(b, "x") }).toEqual({
      midLoad: { loading: true, holder: "b" },
      offered: ["theirs\n"],
      holder: "b",
      asked: 2,
    });
  });
});

describe("a claim the sweep holds", () => {
  test("is not resumed once another window took its lock while the sweep waited on another name", async () => {
    vi.useFakeTimers({ toFake: ["Date", "setTimeout", "clearTimeout", "setInterval", "clearInterval"] });
    plantQueued("x");
    const b = await pumped();
    b.harness.resetLayout([loadedTab(b, "t1")]);
    await settle(b);
    const shown = { holder: manager.holder(name("x")), offered: offered(b) };
    // Stored with no event: the reload's sweep is the first to ask for it, and its grant comes late.
    plantText({ path: PATH, id: "y", keyGen: null, text: "other\n" });
    let letGo!: () => void;
    b.faults.late = { names: (n) => n === name("y"), until: new Promise<void>((resolve) => (letGo = resolve)) };
    vi.spyOn(b.client.api, "readStream").mockResolvedValue(answer(DISK));
    const loading = b.tabs.reloadTabFromDisk("t1");
    await settle(b);
    // Another window takes x's lock from this page while the sweep waits on y.
    manager.client("w2").request(name("x"), { steal: true }, () => new Promise<void>(() => {})).catch(() => {});
    await settle(b);
    letGo();
    await loading;
    await settle(b);

    expect({ shown, hub: contents(b), holder: manager.holder(name("x")) }).toEqual({
      shown: { holder: "b", offered: [`X${DISK}`] },
      hub: NOT_RESUMED,
      holder: "w2",
    });
  });
});
