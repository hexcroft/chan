// @vitest-environment jsdom
//
// What a pumped load does with the recovery copies a closed page left at its path, before its pump dials: a free full replica copy resumes into the load, with the copy's text and queue and a fresh allocator, and its first attach goes out under the copy's own id, which the tab keeps held until that run has gone; two loads of one path each take one copy, in the order they began; a copy another window holds never keeps a free one from a tab; a copy that is not a whole replica naming its own id with a lineage covering its queue is offered, never resumed; a copy held elsewhere that comes free soon after the load still resumes into the untouched tab. While a load runs, nothing else of the page claims its path's copies. What the sweep pairs it reads under each grant, as it reads then, only while the page has not slept, and never a copy a Restore answered. A pumped tab tells a copy that holds nothing new by the server's text its replica last took; a claim kept across a reload that installs no hub is decided again on the text that reload brought.
//
// Each page is loaded through `openPage` with pumped loads on (fresh module instances over the one jsdom localStorage and one FakeLockManager, the page's own socket doubles). A copy another load left is planted as that load wrote it, with its id's lock held by a window of the fake while that writer lives.

import { ChangeSet } from "@codemirror/state";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import {
  closePages,
  holdName,
  openPage,
  pagehide,
  pageshow,
  plantReplica,
  plantText,
  settle,
  storageEvent,
  stored,
  watchStorage,
  type Page,
  type StorageWatch,
} from "../__tests__/recoveryHarness";
import { diskState, hello, L1, peer, resume, snapshot } from "../__tests__/replicaPump";
import type { FileResponse } from "../api/types";
import { copyKey } from "./recoveryCodec";
import type { CopyOffer } from "./recoveryOffers.svelte";
import { applyLocalTransaction, loadReplica, serializeForRecovery } from "./replica/replica";
import type { ReplicaCopy } from "./replica/wire";
import type { FileTab } from "./tabs.svelte";

const PATH = "notes/a.md";
const DISK = "hello\n";
const CAP = 2_097_152;
/// The clocks a test of the sweep's time bounds fakes: Date and the timers, never the microtasks lock grants run on.
const CLOCKS = ["Date", "setTimeout", "clearTimeout", "setInterval", "clearInterval"] as const;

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

/// A replica under `id` of DISK as the server holds it at version 1 of L1, with nothing typed.
function untyped(id: string) {
  return loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content: DISK, authorityEpoch: L1, authorityVersion: 1, mtimeNs: "2000", maxEditableBytes: CAP,
  }, id);
}

/// A replica copy under `id` of DISK as the server holds it at version 1 of L1, with `insert` typed at its start and not yet confirmed: its queue holds `id`:1.
function queued(id: string, insert = "X"): ReplicaCopy {
  return serializeForRecovery(applyLocalTransaction(untyped(id), ChangeSet.of({ from: 0, insert }, DISK.length)).replica);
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

function answer(content: string, extra: Partial<FileResponse> = {}): FileResponse {
  return {
    path: PATH, content, mtime: 2, mtime_ns: "2000", authority_version: 1, authority_epoch: L1, writable: true, max_editable_bytes: CAP, ...extra,
  };
}

/// Loads tab `id` from a read that answers `content` (DISK unless told otherwise).
async function load(p: Page, id = "t1", content = DISK): Promise<void> {
  vi.spyOn(p.client.api, "readStream").mockResolvedValue(answer(content));
  await p.tabs.reloadTabFromDisk(id);
  await settle(p);
}

/// Holds back this page's grant of `id`'s name until the returned step lets it go, as a browser that runs the grant's task late.
function grantLate(p: Page, id: string): () => void {
  let letGo!: () => void;
  p.faults.late = { names: (n) => n === name(id), until: new Promise<void>((resolve) => (letGo = resolve)) };
  return letGo;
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

/// A key as planted: its bytes, to tell whether it still holds them.
interface Planted {
  readonly key: string;
  readonly raw: string | null;
}

function planted(key: string): Planted {
  return { key, raw: localStorage.getItem(key) };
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

  test("a copy a later load's sweep holds for an earlier load still reading stays this page's: another window that asks for it meanwhile waits, and the earlier load resumes it", async () => {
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
    // Another window asks for the newer copy's id between the two loads' sweeps.
    holdName(manager, "w", name("n"));
    await settle(b);
    const between = { holder: manager.holder(name("n")), waiting: manager.waiting(name("n")) };
    slow.release();
    await first;
    await settle(b);

    expect({ between, t1: contents(b, "t1"), t2: contents(b, "t2"), holder: manager.holder(name("n")) }).toEqual({
      between: { holder: "b", waiting: 1 },
      t1: { text: `N${DISK}`, queue: ["n:1"] },
      t2: { text: `O${DISK}`, queue: ["o:1"] },
      holder: "b",
    });
  });

  test("a queued copy whose text equals the text the load read resumes with its queue and is never removed as equal", async () => {
    plantQueued("x");
    const b = await pumped();
    b.harness.resetLayout([openingTab(b, "t1")]);
    await settle(b);
    await load(b, "t1", `X${DISK}`);

    expect({ hub: contents(b), attaches: attaches(b), holder: manager.holder(name("x")), offered: offered(b) }).toEqual({
      hub: { text: `X${DISK}`, queue: ["x:1"] },
      attaches: ["x"],
      holder: "b",
      offered: [],
    });
  });

  test("the newest copy a load takes is its tab's own offer and the others extras: a tab that loads later takes an extra over", async () => {
    plantText({ path: PATH, id: "o", keyGen: null, text: "older\n", writtenAt: Date.now() - 1_000 });
    plantText({ path: PATH, id: "n", keyGen: null, text: "newer\n", writtenAt: Date.now() });
    const b = await pumped();
    b.harness.resetLayout([openingTab(b, "t1"), openingTab(b, "t2")]);
    await settle(b);
    await load(b, "t1");
    const alone = offered(b, "t1");
    await load(b, "t2");

    expect({ alone, t1: offered(b, "t1"), t2: offered(b, "t2"), holders: [manager.holder(name("n")), manager.holder(name("o"))] }).toEqual({
      alone: ["newer\n", "older\n"],
      t1: ["newer\n"],
      t2: ["older\n"],
      holders: ["b", "b"],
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

  // Control: neither entry is a full replica copy, so the sweep has nothing it may resume and leaves both to the offers.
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

  test("resumes into the untouched tab when its window goes just under ten seconds after the load, attaching anew under the copy's id", async () => {
    const b = await heldAtLoad();
    const before = { hub: contents(b), offers: offers(b).length };
    vi.advanceTimersByTime(9_999);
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

  // Each case below breaks one condition of the late resume (the ten seconds, an untouched tab, no capture or discard by a close, no question), so the copy is only offered.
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

describe("a copy another window held at the load, granted once the tab's pump follows its file", () => {
  const MOVED = "notes/b.md";
  const AWAY = "4d".repeat(16);
  const BACK = "4e".repeat(16);

  function moved(from: string, to: string, done: boolean, intent: string): Record<string, unknown> {
    return { type: "moved", from, to, epoch: L1, intent_id: intent, done };
  }

  /// Another load of PATH that runs while the copy's grant comes: a Reload of another tab whose read is still out (it fails once let go), or a place among the path's loads taken by hand.
  type Other = "a Reload of another tab" | "a load slot taken by hand" | "none";

  /// Page b with tab t1 of PATH loaded over DISK while window w holds the copy x it left there, so the sweep left x waiting for its grant; the pump has dialed PATH and its attach is not answered yet. With `other`, the second load of PATH has begun.
  async function heldWhileLoaded(other: Other): Promise<{ b: Page; end: () => Promise<void>; x: Planted }> {
    vi.useFakeTimers({ toFake: [...CLOCKS] });
    const key = plantQueued("x");
    const x = { key, raw: localStorage.getItem(key) };
    holdName(manager, "w", name("x"));
    const b = await pumped();
    b.harness.resetLayout(other === "a Reload of another tab" ? [openingTab(b, "t1"), openingTab(b, "t2")] : [openingTab(b, "t1")]);
    await settle(b);
    await load(b);
    if (other === "a load slot taken by hand") {
      const slot = b.offers.beginLoadSlot("t2", "life2", 1, PATH);
      return { b, end: async () => b.offers.endLoadSlot(slot), x };
    }
    if (other === "a Reload of another tab") {
      let fail!: () => void;
      vi.mocked(b.client.api.readStream).mockImplementationOnce(
        () => new Promise((_resolve, reject) => (fail = () => reject(new b.client.ApiError(500, "unavailable")))),
      );
      const reading = b.tabs.reloadTabFromDisk("t2");
      await settle(b);
      return { b, end: async () => (fail(), await reading), x };
    }
    return { b, end: async () => {}, x };
  }

  /// The pump's first attach is answered by the word that the file moved to MOVED, so it probes there; `commit` answers the probe for the same document, so the tab moves there.
  async function hop(b: Page, commit: boolean): Promise<void> {
    b.sync!.lastDocSocket().deliver(hello(), moved(PATH, MOVED, true, AWAY));
    await settle(b);
    if (!commit) return;
    b.sync!.lastDocSocket().deliver(hello(), resume(1, L1));
    await settle(b);
  }

  /// From MOVED, a live word that the file moves back to PATH: the follow looks it up at MOVED after its backoff, is redirected, and the probe at PATH resumes, so the tab is back at PATH with two renames followed.
  async function back(b: Page): Promise<void> {
    b.sync!.lastDocSocket().deliver(moved(MOVED, PATH, false, BACK));
    await settle(b);
    await vi.advanceTimersByTimeAsync(1_000);
    await settle(b);
    b.sync!.lastDocSocket().deliver(hello(), moved(MOVED, PATH, true, BACK));
    await settle(b);
    b.sync!.lastDocSocket().deliver(hello(), resume(1, L1));
    await settle(b);
  }

  /// What the tab shows once everything ended: whether its pump is the one it had before the grant, where it is and how many renames it followed since the load, its text, what each tab of the layout is offered, and whether x is still stored as planted.
  function after(b: Page, pump: unknown, renames: number, x: Planted) {
    const tabs = Object.fromEntries((b.harness.readTab("t2") ? ["t1", "t2"] : ["t1"]).map((id) => [id, offered(b, id)]));
    return {
      pump: b.tabDocs.pumpFor("t1") === pump,
      path: tab(b).path,
      renames: b.tabs.renamesFollowed("t1") - renames,
      text: b.tabDocs.hubFor("t1")?.text(),
      offered: tabs,
      kept: localStorage.getItem(x.key) === x.raw,
    };
  }

  test("keeps the pump and its text while that pump probes the path the file moved to, and offers the copy there", async () => {
    const { b, x } = await heldWhileLoaded("none");
    const renames = b.tabs.renamesFollowed("t1");
    await hop(b, false);
    const pump = b.tabDocs.pumpFor("t1");
    const probing = { following: pump?.following()?.target, dialed: b.sync!.lastDocSocket().param("path") };
    manager.kill("w");
    await settle(b);
    const granted = { pump: b.tabDocs.pumpFor("t1") === pump, text: b.tabDocs.hubFor("t1")?.text(), offered: offered(b) };
    b.sync!.lastDocSocket().deliver(hello(), resume(1, L1));
    await settle(b);

    expect({ probing, granted, after: after(b, pump, renames, x) }).toEqual({
      probing: { following: MOVED, dialed: MOVED },
      granted: { pump: true, text: DISK, offered: [`X${DISK}`] },
      after: { pump: true, path: MOVED, renames: 1, text: DISK, offered: { t1: [] }, kept: true },
    });
  });

  // Each row holds the copy's path open by another load, which keeps the claim waiting while the tab is away; the controls hold nothing open, so the claim ends when the tab leaves the path and nothing is granted to it there.
  test.each([
    { name: "a Reload of another tab", other: "a Reload of another tab" as Other, offered: { t1: [], t2: [`X${DISK}`] } },
    { name: "a load slot taken by hand", other: "a load slot taken by hand" as Other, offered: { t1: [] } },
    { name: "nothing (control)", other: "none" as Other, offered: { t1: [] } },
  ])("keeps the pump and its text once the tab followed its file to another path, with its old path held open by $name", async ({ other, offered: expected }) => {
    const { b, end, x } = await heldWhileLoaded(other);
    const renames = b.tabs.renamesFollowed("t1");
    await hop(b, true);
    const pump = b.tabDocs.pumpFor("t1");
    manager.kill("w");
    await settle(b);
    const granted = { pump: b.tabDocs.pumpFor("t1") === pump, text: b.tabDocs.hubFor("t1")?.text() };
    await end();
    await settle(b);

    expect({ granted, after: after(b, pump, renames, x) }).toEqual({
      granted: { pump: true, text: DISK },
      after: { pump: true, path: MOVED, renames: 1, text: DISK, offered: expected, kept: true },
    });
  });

  test.each([
    { name: "a Reload of another tab", other: "a Reload of another tab" as Other, offered: { t1: [`X${DISK}`], t2: [] } },
    { name: "a load slot taken by hand", other: "a load slot taken by hand" as Other, offered: { t1: [`X${DISK}`] } },
    { name: "nothing (control)", other: "none" as Other, offered: { t1: [`X${DISK}`] } },
  ])("keeps the pump and its text once the tab followed its file away and back to its path, held open by $name, and offers the copy there", async ({ other, offered: expected }) => {
    const { b, end, x } = await heldWhileLoaded(other);
    const renames = b.tabs.renamesFollowed("t1");
    await hop(b, true);
    await back(b);
    const pump = b.tabDocs.pumpFor("t1");
    const returned = { path: tab(b).path, renames: b.tabs.renamesFollowed("t1") - renames, following: pump?.following() ?? null };
    manager.kill("w");
    await settle(b);
    await end();
    await settle(b);

    expect({ returned, after: after(b, pump, renames, x) }).toEqual({
      returned: { path: PATH, renames: 2, following: null },
      after: { pump: true, path: PATH, renames: 2, text: DISK, offered: expected, kept: true },
    });
  });
});

describe("a copy another window held at the load, granted while the tab's pump checks whether its file is gone", () => {
  test("keeps the pump and its text through the resume of the attach the check's 404 entitled, and the removed behind that resume marks the tab missing with the copy offered", async () => {
    vi.useFakeTimers({ toFake: [...CLOCKS] });
    const x = planted(plantQueued("x"));
    holdName(manager, "w", name("x"));
    const b = await pumped();
    b.harness.resetLayout([openingTab(b, "t1")]);
    await settle(b);
    await load(b);
    const sync = b.sync!;
    sync.lastDocSocket().deliver(hello(), resume(1, L1));
    await settle(b);
    vi.spyOn(b.client.api, "probeFile").mockResolvedValue("absent");
    sync.lastDocSocket().deliver({ type: "removed" });
    await settle(b);
    const fresh = sync.lastDocSocket();
    fresh.deliver(hello(), resume(1, L1), ...diskState());
    await settle(b);
    const pump = b.tabDocs.pumpFor("t1");
    const resumed = { checking: pump?.reading().checking, sockets: sync.docSockets.length };
    manager.kill("w");
    await settle(b);
    const granted = { pump: b.tabDocs.pumpFor("t1") === pump, text: b.tabDocs.hubFor("t1")?.text(), offered: offered(b) };
    fresh.deliver({ type: "removed" });
    await settle(b);

    expect({ resumed, granted, after: { pump: b.tabDocs.pumpFor("t1") === pump, missing: pump?.reading().missing, text: b.tabDocs.hubFor("t1")?.text(), offered: offered(b), kept: localStorage.getItem(x.key) === x.raw, pushed: fresh.pushes().length } }).toEqual({
      resumed: { checking: true, sockets: 2 },
      granted: { pump: true, text: DISK, offered: [`X${DISK}`] },
      after: { pump: true, missing: true, text: DISK, offered: [`X${DISK}`], kept: true, pushed: 0 },
    });
  });
});

describe("a grant while the load still runs", () => {
  const TIMERS = { toFake: ["Date", "setTimeout", "clearTimeout", "setInterval", "clearInterval"] as const };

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

describe("what the sweep reads under a grant", () => {
  test("a copy its writer rewrote in place after the sweep's scan and before the page's grant ran resumes as it reads under the grant", async () => {
    vi.useFakeTimers({ toFake: [...CLOCKS] });
    plantQueued("x", "X");
    const b = await pumped();
    const letGo = grantLate(b, "x");
    b.harness.resetLayout([openingTab(b, "t1")]);
    await settle(b);
    vi.spyOn(b.client.api, "readStream").mockResolvedValue(answer(DISK));
    const loading = b.tabs.reloadTabFromDisk("t1");
    await settle(b);
    const sweeping = { loading: tab(b).loading, sockets: attaches(b).length };
    plantQueued("x", "Z");
    letGo();
    await loading;
    await settle(b);

    expect({ sweeping, hub: contents(b), attaches: attaches(b), offered: offered(b) }).toEqual({
      sweeping: { loading: true, sockets: 0 },
      hub: { text: `Z${DISK}`, queue: ["x:1"] },
      attaches: ["x"],
      offered: [],
    });
  });

  test("a copy a later generation of its history replaced after the sweep's scan and before the page's grant ran is not resumed: the later one is offered", async () => {
    vi.useFakeTimers({ toFake: [...CLOCKS] });
    plantQueued("x");
    const b = await pumped();
    const letGo = grantLate(b, "x");
    b.harness.resetLayout([openingTab(b, "t1")]);
    await settle(b);
    vi.spyOn(b.client.api, "readStream").mockResolvedValue(answer(DISK));
    const loading = b.tabs.reloadTabFromDisk("t1");
    await settle(b);
    // Its writer's next copy, of the same history at the next generation, under a key of its own.
    plantText({ path: PATH, id: "z", keyGen: 2, gen: 2, history: "h-x", text: "later\n" });
    letGo();
    await loading;
    await settle(b);

    expect({ hub: contents(b), offered: offered(b) }).toEqual({ hub: NOT_RESUMED, offered: ["later\n"] });
  });

  test("a copy granted to a sweep that waited across a sleep on another name is not resumed: it is offered once the page has woken", async () => {
    vi.useFakeTimers({ toFake: [...CLOCKS] });
    plantQueued("x");
    const b = await pumped();
    b.harness.resetLayout([openingTab(b, "t1")]);
    await settle(b);
    // Stored with no event: the load's sweep is the first to ask for it, and its grant comes late.
    plantText({ path: PATH, id: "y", keyGen: null, text: "other\n" });
    const letGo = grantLate(b, "y");
    vi.spyOn(b.client.api, "readStream").mockResolvedValue(answer(DISK));
    const loading = b.tabs.reloadTabFromDisk("t1");
    await settle(b);
    const gen = b.copies.lifeGen();
    const sweeping = { loading: tab(b).loading, holder: manager.holder(name("x")) };
    pagehide(b, true);
    pageshow(b, true);
    await settle(b);
    const woke = { armed: b.copies.doubtArmed(), genMoved: b.copies.lifeGen() !== gen, loading: tab(b).loading };
    letGo();
    await loading;
    await settle(b);

    expect({ sweeping, woke, loading: tab(b).loading, hub: contents(b), offered: [...offered(b)].sort(), holder: manager.holder(name("x")) }).toEqual({
      sweeping: { loading: true, holder: "b" },
      woke: { armed: false, genMoved: true, loading: true },
      loading: false,
      hub: NOT_RESUMED,
      offered: [`X${DISK}`, "other\n"].sort(),
      holder: "b",
    });
  });
});

/// How a scan falls short of the key that holds a later generation: every read of it throws, or the walk of the store's keys throws as it reaches it.
type Fault = "read" | "walk";

/// Arms `fault` on `key`: for good, or with `once` for the first read or walk that reaches it only.
function armFault(watch: StorageWatch, key: string, fault: Fault | "none", once: boolean): void {
  let spent = false;
  const hits = (k: string): boolean => {
    if (k !== key || spent) return false;
    spent = once;
    return true;
  };
  if (fault === "read") watch.readFault = hits;
  if (fault === "walk") watch.keyFault = hits;
}

/// Stores the next generation of x's history, as its writer would at PATH under a key of its own, and arms `fault` on that key: for good, or with `once` for the first read or walk that reaches it only.
function storeLater(watch: StorageWatch, fault: Fault | "none", once = false): Planted {
  const later = planted(plantText({ path: PATH, id: "z", keyGen: 2, gen: 2, history: "h-x", text: "later\n" }));
  armFault(watch, later.key, fault, once);
  return later;
}

/// Stores a copy of another file under a key of its own, as another window would, and arms `fault` on that key for the first read or walk that reaches it only: one scan falls short at a key that holds nothing of PATH.
function storeElsewhere(watch: StorageWatch, fault: Fault): Planted {
  const other = planted(plantText({ path: "notes/other.md", id: "q", keyGen: null, text: "other\n" }));
  armFault(watch, other.key, fault, true);
  return other;
}

/// Plants an untyped copy under `id`'s protected key at PATH: DISK at version 1 of L1, nothing queued, and an empty lineage, so it names no edit.
function plantUntyped(id: string): Planted {
  return planted(plantReplica({ path: PATH, id, copy: serializeForRecovery(untyped(id)), lineage: [] }));
}

/// Has page `b` decide its offers again `times` times, each from the store as it reads then, as the storage event of another window's write to `at` makes it do.
async function rescan(b: Page, at: Planted, times = 3): Promise<void> {
  for (let i = 0; i < times; i += 1) {
    storageEvent(b, at.key, null, at.raw);
    await settle(b);
  }
}

/// What tab t1 shows once its grant was acted on and every socket it dialed went live: its hub, the ids it dialed under (its own allocator as "own"), how many pushes it sent, what it is offered, and whether each key still holds the bytes planted there. The store's faults are lifted first, so the keys read as stored.
function outcome(b: Page, watch: StorageWatch, keys: readonly Planted[]) {
  watch.readFault = null;
  watch.keyFault = null;
  const allocator = b.copies.copyFieldsOf(tab(b).tabLifetimeId).copyId;
  return {
    hub: contents(b),
    dialed: attaches(b).map((c) => (c === allocator ? "own" : c)),
    pushed: b.sync!.docSockets.flatMap((s) => s.pushes()).length,
    offered: offered(b),
    kept: keys.map(({ key, raw }) => localStorage.getItem(key) === raw),
  };
}

describe("a copy granted to the sweep while a later generation of its history is stored", () => {
  // The sweep resumes or removes a copy it was granted only on a scan under that grant that listed and read every key: a key it missed may hold a later generation that supersedes the copy, whose queued edit would then be sent again. Where that scan falls short the copy is offered as it reads, and nothing is resumed or removed. The later generation is stored after the sweep's first scan, while the grant is held back.

  /// Loads t1 over copy x, planted before, whose grant this page holds back past the sweep's first scan: `meanwhile` runs, then the grant goes. Answers once the load has ended and its socket is live, with what `meanwhile` answered.
  async function sweptWithLateGrant<T>(meanwhile: () => T): Promise<{ b: Page; made: T }> {
    vi.useFakeTimers({ toFake: [...CLOCKS] });
    const b = await pumped();
    const letGo = grantLate(b, "x");
    b.harness.resetLayout([openingTab(b, "t1")]);
    await settle(b);
    vi.spyOn(b.client.api, "readStream").mockResolvedValue(answer(DISK));
    const loading = b.tabs.reloadTabFromDisk("t1");
    await settle(b);
    const made = meanwhile();
    letGo();
    await loading;
    await settle(b);
    b.sync!.goLive(b.sync!.lastDocSocket());
    await settle(b);
    return { b, made };
  }

  test.each([
    { name: "fails to read the later generation", fault: "read" as Fault },
    { name: "stops listing keys at the later one", fault: "walk" as Fault },
  ])("with a queued edit, when the scan under the grant $name: the load dials under its own id and pushes nothing, and the copy is offered with both keys kept", async ({ fault }) => {
    const watch = watchStorage(manager);
    const x = planted(plantQueued("x"));
    const { b, made: later } = await sweptWithLateGrant(() => storeLater(watch, fault));

    expect(outcome(b, watch, [x, later])).toEqual({ hub: NOT_RESUMED, dialed: ["own"], pushed: 0, offered: [`X${DISK}`], kept: [true, true] });
  });

  test("with a queued edit, when the scan under the grant lists and reads every key and nothing later is stored, the copy resumes into the load (control)", async () => {
    const watch = watchStorage(manager);
    plantQueued("x");
    const { b } = await sweptWithLateGrant(() => null);

    expect(outcome(b, watch, [])).toEqual({ hub: { text: `X${DISK}`, queue: ["x:1"] }, dialed: ["x"], pushed: 1, offered: [], kept: [] });
  });

  // An inert copy equal to the loaded text is removed under its grant as holding nothing new; a scan under the grant that missed its later generation keeps it, which the next decision, reading every key, then finds superseded and leaves stored. The controls read every key: with the later generation there the copy is superseded and kept, and with none it is removed.
  test.each([
    { name: "fails once to read the later key", fault: "read" as Fault | "none", later: true, kept: [true, true], offered: ["later\n"] },
    { name: "stops listing once at the later key", fault: "walk" as Fault | "none", later: true, kept: [true, true], offered: ["later\n"] },
    { name: "reads every key (control)", fault: "none" as Fault | "none", later: true, kept: [true, true], offered: ["later\n"] },
    { name: "finds nothing later (control)", fault: "none" as Fault | "none", later: false, kept: [false], offered: [] },
  ])("with nothing typed and the loaded text, when the scan under the grant $name: nothing resumes, and the copy's key is kept only beside a later generation", async ({ fault, later, kept, offered: expected }) => {
    const watch = watchStorage(manager);
    const x = planted(plantReplica({ path: PATH, id: "x", copy: serializeForRecovery(untyped("x")), lineage: [] }));
    const { b, made } = await sweptWithLateGrant(() => (later ? [storeLater(watch, fault, true)] : []));

    expect(outcome(b, watch, [x, ...made])).toEqual({ hub: NOT_RESUMED, dialed: ["own"], pushed: 0, offered: expected, kept });
  });

  // A fault that lasts keeps every scan short of the later generation, the decision's after the grant's included: an inert copy equal to the loaded text is removed only on a scan that read every key, so it stays stored and offered however often the offers are decided again.
  test.each([
    { name: "every read of the later key fails", fault: "read" as Fault },
    { name: "every walk stops at the later key", fault: "walk" as Fault },
  ])("with nothing typed and the loaded text, while $name: nothing resumes, and through repeated scans the copy stays offered with both keys kept", async ({ fault }) => {
    const watch = watchStorage(manager);
    const x = plantUntyped("x");
    const { b, made: later } = await sweptWithLateGrant(() => storeLater(watch, fault));
    await rescan(b, later);

    expect(outcome(b, watch, [x, later])).toEqual({ hub: NOT_RESUMED, dialed: ["own"], pushed: 0, offered: [DISK], kept: [true, true] });
  });

  // The scan under the grant falls short once at a key that holds nothing of this file, and the decision after it reads every key: nothing later is stored, so the inert copy goes.
  test.each([
    { name: "fails once to read", fault: "read" as Fault },
    { name: "stops listing once at", fault: "walk" as Fault },
  ])("with nothing typed and the loaded text, when the scan under the grant $name another file's key: the decision reads every key and removes the copy (control)", async ({ fault }) => {
    const watch = watchStorage(manager);
    const x = plantUntyped("x");
    const { b, made: other } = await sweptWithLateGrant(() => storeElsewhere(watch, fault));

    expect(outcome(b, watch, [x, other])).toEqual({ hub: NOT_RESUMED, dialed: ["own"], pushed: 0, offered: [], kept: [false, true] });
  });
});

describe("a copy another window held at the load, granted while a later generation of its history is stored", () => {
  // The late grant resumes a copy only on a scan that listed and read every key: a key it missed may hold a later generation that supersedes the copy, whose queued edit would then be sent again. Where that scan falls short the copy is offered as it reads, with the load's pump kept and nothing removed. The later generation is stored after the load, while another window still holds the copy.

  /// Loads t1 over DISK while window w holds copy x, planted before, so the sweep leaves x waiting for its grant; the load's socket is live. `meanwhile` runs, then w goes, and every socket dialed since goes live. Answers the page, what `meanwhile` answered, and whether the load's pump still serves t1.
  async function grantedLate<T>(meanwhile: () => T): Promise<{ b: Page; made: T; pumpKept: boolean }> {
    vi.useFakeTimers({ toFake: [...CLOCKS] });
    holdName(manager, "w", name("x"));
    const b = await pumped();
    b.harness.resetLayout([openingTab(b, "t1")]);
    await settle(b);
    await load(b);
    b.sync!.goLive(b.sync!.lastDocSocket());
    await settle(b);
    const pump = b.tabDocs.pumpFor("t1");
    const sockets = attaches(b).length;
    const made = meanwhile();
    manager.kill("w");
    await settle(b);
    for (const s of b.sync!.docSockets.slice(sockets)) b.sync!.goLive(s);
    await settle(b);
    return { b, made, pumpKept: b.tabDocs.pumpFor("t1") === pump };
  }

  test.each([
    { name: "fails to read the later generation", fault: "read" as Fault },
    { name: "stops listing keys at the later one", fault: "walk" as Fault },
  ])("is not resumed when the grant's scan $name: the load's pump stays and pushes nothing, and the copy is offered with both keys kept", async ({ fault }) => {
    const watch = watchStorage(manager);
    const x = planted(plantQueued("x"));
    const { b, made: later, pumpKept } = await grantedLate(() => storeLater(watch, fault));

    expect({ pumpKept, ...outcome(b, watch, [x, later]) }).toEqual({
      pumpKept: true, hub: NOT_RESUMED, dialed: ["own"], pushed: 0, offered: [`X${DISK}`], kept: [true, true],
    });
  });

  test("is not resumed when the grant's scan lists and reads every key: the later generation is offered and both keys are kept (control)", async () => {
    const watch = watchStorage(manager);
    const x = planted(plantQueued("x"));
    const { b, made: later, pumpKept } = await grantedLate(() => storeLater(watch, "none"));

    expect({ pumpKept, ...outcome(b, watch, [x, later]) }).toEqual({
      pumpKept: true, hub: NOT_RESUMED, dialed: ["own"], pushed: 0, offered: ["later\n"], kept: [true, true],
    });
  });

  test("resumes when the grant's scan lists and reads every key and nothing later is stored, its queued edit pushed once under its id (control)", async () => {
    const watch = watchStorage(manager);
    plantQueued("x");
    const { b, pumpKept } = await grantedLate(() => null);

    expect({ pumpKept, ...outcome(b, watch, []) }).toEqual({ pumpKept: false, hub: { text: `X${DISK}`, queue: ["x:1"] }, dialed: ["own", "x"], pushed: 1, offered: [], kept: [] });
  });

  // An inert copy equal to the loaded text that the grant's scan cannot resume is decided next, and removed only on a scan that read every key: a fault that lasts keeps it stored and offered however often the offers are decided again.
  test.each([
    { name: "every read of the later key fails", fault: "read" as Fault },
    { name: "every walk stops at the later key", fault: "walk" as Fault },
  ])("with nothing typed and the loaded text, is not resumed while $name: the load's pump stays, and through repeated scans the copy stays offered with both keys kept", async ({ fault }) => {
    const watch = watchStorage(manager);
    const x = plantUntyped("x");
    const { b, made: later, pumpKept } = await grantedLate(() => storeLater(watch, fault));
    await rescan(b, later);

    expect({ pumpKept, ...outcome(b, watch, [x, later]) }).toEqual({
      pumpKept: true, hub: NOT_RESUMED, dialed: ["own"], pushed: 0, offered: [DISK], kept: [true, true],
    });
  });

  // The grant's scan falls short once at a key that holds nothing of this file, so the copy does not resume; the decision after it reads every key, finds nothing later and removes the inert copy.
  test.each([
    { name: "fails once to read", fault: "read" as Fault },
    { name: "stops listing once at", fault: "walk" as Fault },
  ])("with nothing typed and the loaded text, is not resumed when the grant's scan $name another file's key: the load's pump stays, and the decision reads every key and removes the copy (control)", async ({ fault }) => {
    const watch = watchStorage(manager);
    const x = plantUntyped("x");
    const { b, made: other, pumpKept } = await grantedLate(() => storeElsewhere(watch, fault));

    expect({ pumpKept, ...outcome(b, watch, [x, other]) }).toEqual({
      pumpKept: true, hub: NOT_RESUMED, dialed: ["own"], pushed: 0, offered: [], kept: [false, true],
    });
  });
});

describe("a claim a Restore answered", () => {
  test("is not taken over by a later load's sweep while its key waits for the restoring tab's own copy", async () => {
    const watch = watchStorage(manager);
    const ownKey = plantQueued("o", "O", Date.now());
    const extraKey = plantQueued("e", "E", Date.now() - 1_000);
    const b = await pumped();
    b.harness.resetLayout([loadedTab(b, "t1"), openingTab(b, "t2")]);
    await settle(b);
    const before = offers(b).map((o) => o.key);
    // The restoring tab's own copy cannot be stored, so the extra it restores stays stored, claimed and answered.
    watch.writeFault = (key) => (key.startsWith("chan:recovery:") && key !== ownKey && key !== extraKey ? new DOMException("full", "QuotaExceededError") : undefined);
    const extra = offers(b)[1]!;
    const restored = await b.offers.restoreCopyOffer(tab(b).tabLifetimeId, extra, () => b.tabs.keepTabText(tab(b), extra.text) === "applied");
    await settle(b);
    await load(b, "t2");

    expect({
      before,
      restored,
      t1: offered(b, "t1"),
      t2: contents(b, "t2"),
      t2offers: offered(b, "t2"),
      kept: localStorage.getItem(extraKey) !== null,
      holder: manager.holder(name("e")),
    }).toEqual({
      before: [ownKey, extraKey],
      restored: "applied",
      t1: [`O${DISK}`],
      t2: NOT_RESUMED,
      t2offers: [],
      kept: true,
      holder: "b",
    });
  });
});

describe("equality on a pumped tab", () => {
  test("compares a copy with the server's text the tab's replica last took, never the tab's saved text", async () => {
    const b = await pumped();
    b.harness.resetLayout([openingTab(b, "t1")]);
    await settle(b);
    await load(b);
    const s = b.sync!.goLive(b.sync!.lastDocSocket());
    await settle(b);
    expect(b.tabs.setTabContentByPerson(tab(b), `A${DISK}`)).toBe("applied");
    await settle(b);
    // A peer appends a line at the load's version: S and T move on, the tab's saved text does not.
    s.deliver(peer(DISK.length, { from: DISK.length, insert: "P\n" }, 1));
    await settle(b);
    const state = { synced: b.tabDocs.replicaSynced("t1"), saved: tab(b).saved, text: b.tabDocs.hubFor("t1")!.text() };
    const staleKey = plantText({ path: PATH, id: "s", keyGen: null, text: DISK });
    storageEvent(b, staleKey, null, localStorage.getItem(staleKey));
    const syncedKey = plantText({ path: PATH, id: "e", keyGen: null, text: `${DISK}P\n` });
    storageEvent(b, syncedKey, null, localStorage.getItem(syncedKey));
    await settle(b);

    expect({ state, offered: offered(b), staleKept: localStorage.getItem(staleKey) !== null, syncedKept: localStorage.getItem(syncedKey) !== null }).toEqual({
      state: { synced: `${DISK}P\n`, saved: DISK, text: `A${DISK}P\n` },
      offered: [DISK],
      staleKept: true,
      syncedKept: false,
    });
  });
});

describe("a claim its tab held across a reload that installs no hub", () => {
  /// A loaded tab of PATH showing DISK whose claimed copy "theirs\n" is offered, then a Reload that reads "theirs\n" in more bytes than the server lets a hub edit.
  async function reloadToTheCopysText(sync: boolean) {
    const key = plantText({ path: PATH, id: "x", keyGen: null, text: "theirs\n" });
    const b = await openPage(manager, "b", sync ? { sync: true } : {});
    b.harness.resetLayout([loadedTab(b, "t1")]);
    await settle(b);
    const before = offered(b);
    vi.spyOn(b.client.api, "readStream").mockResolvedValue(answer("theirs\n", { max_editable_bytes: 3 }));
    await b.tabs.reloadTabFromDisk("t1");
    await settle(b);
    return { before, after: offered(b), saved: tab(b).saved, hub: b.tabDocs.hubFor("t1") !== undefined, kept: localStorage.getItem(key) !== null, holder: manager.holder(name("x")) };
  }

  test("is decided again on the text the reload brought with replica sync on: a copy equal to it is removed under its lock and offered no more", async () => {
    expect(await reloadToTheCopysText(true)).toEqual({ before: ["theirs\n"], after: [], saved: "theirs\n", hub: false, kept: false, holder: null });
  });

  // Control: with replica sync off no load slot fences the path, and the offers decide the claim again once the tab has loaded.
  test("is decided again on the text the reload brought with replica sync off", async () => {
    expect(await reloadToTheCopysText(false)).toEqual({ before: ["theirs\n"], after: [], saved: "theirs\n", hub: false, kept: false, holder: null });
  });
});

describe("a lock answer the sweep waits for", () => {
  /// A load of t1 over a free queued copy of x whose grant this page runs only once the returned step lets it go.
  async function loadWithLateAnswer(): Promise<{ b: Page; letGo: () => void; loading: Promise<unknown> }> {
    vi.useFakeTimers({ toFake: [...CLOCKS] });
    plantQueued("x");
    const b = await pumped();
    const letGo = grantLate(b, "x");
    b.harness.resetLayout([openingTab(b, "t1")]);
    await settle(b);
    vi.spyOn(b.client.api, "readStream").mockResolvedValue(answer(DISK));
    const loading = b.tabs.reloadTabFromDisk("t1");
    await settle(b);
    return { b, letGo, loading };
  }

  test("coming just inside one second is the sweep's: the copy resumes into the load, which dials once, under the copy's id", async () => {
    const { b, letGo, loading } = await loadWithLateAnswer();
    vi.advanceTimersByTime(999);
    await settle(b);
    const at999 = { loading: tab(b).loading, sockets: attaches(b).length };
    letGo();
    await loading;
    await settle(b);

    expect({ at999, hub: contents(b), attaches: attaches(b), offered: offered(b) }).toEqual({
      at999: { loading: true, sockets: 0 },
      hub: { text: `X${DISK}`, queue: ["x:1"] },
      attaches: ["x"],
      offered: [],
    });
  });

  test("coming just outside one second counts as refused: the load ends and dials under its own allocator, and the grant soon after resumes the copy", async () => {
    const { b, letGo, loading } = await loadWithLateAnswer();
    vi.advanceTimersByTime(999);
    await settle(b);
    const at999 = { loading: tab(b).loading, sockets: attaches(b).length };
    vi.advanceTimersByTime(2);
    await settle(b);
    const allocator = b.copies.copyFieldsOf(tab(b).tabLifetimeId).copyId;
    const at1001 = { loading: tab(b).loading, dialed: attaches(b).map((c) => (c === allocator ? "own" : c)), hub: contents(b) };
    expect({ at999, at1001 }).toEqual({
      at999: { loading: true, sockets: 0 },
      at1001: { loading: false, dialed: ["own"], hub: NOT_RESUMED },
    });
    await loading;
    b.sync!.goLive(b.sync!.lastDocSocket());
    await settle(b);
    vi.advanceTimersByTime(1_000);
    letGo();
    await settle(b);

    expect({ hub: contents(b), lastAttach: attaches(b).at(-1), sockets: attaches(b).length, offered: offered(b), holder: manager.holder(name("x")) }).toEqual({
      hub: { text: `X${DISK}`, queue: ["x:1"] },
      lastAttach: "x",
      sockets: 2,
      offered: [],
      holder: "b",
    });
  });
});
