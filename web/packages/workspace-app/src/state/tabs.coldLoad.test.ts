// @vitest-environment jsdom
//
// A pumped load whose read of a tab's path finds no file, at a tab that had no hub, no pump and no buffer as the load began, follows the file from the one full replica copy a closed page left there. The copy is claimed, restored under an allocator the load leases with its lineage and loss evidence, into a hub whose budget is the server's write limit, and the pump bound there first looks the file up at the path, attach-only, from the copy's history: a redirect takes the tab to where the file went and pushes the copy's queued edit there, a resume at the path attaches there, and a refusal is checked as any word that the file is gone, ending missing with the text kept. A tab with text of its own, a copy given back under its grant, a copy over the budget or one that never decodes, an ambiguous or unclaimable copy and the person's typing while the claim is out each leave the tab missing as before, with the copy kept and offered.
//
// Each page is loaded through `openPage` with pumped loads on: the real tab, registry, offers, sync module and pump over one FakeLockManager and the jsdom localStorage, with the page's own document socket doubles. The copy another load left is planted as that load wrote it.

import { ChangeSet } from "@codemirror/state";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, holdName, openPage, plantReplica, plantText, settle, watchStorage, type Page } from "../__tests__/recoveryHarness";
import { errorFrame, hello, L1, resume } from "../__tests__/replicaPump";
import type { DocSocket } from "../__tests__/replicaSync";
import type { LostRef } from "./recoveryCodec";
import { applyLocalTransaction, loadReplica, serializeForRecovery } from "./replica/replica";
import type { ReplicaCopy } from "./replica/wire";
import type { FileTab } from "./tabs.svelte";

const A = "notes/a.md";
const B = "notes/b.md";
const DISK = "hello\n";
/// The server's write limit, the budget a hub built with no read takes.
const LIMIT = 2_097_152;
const AWAY = "4d".repeat(16);
/// The clocks a test of the claim's time bound fakes: Date and the timers, never the microtasks lock grants run on.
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

/// A replica copy under `id` of `content` as the server holds it at version 1 of `epoch` (none: a load that named no epoch), with "X" typed at its start and not yet confirmed: its queue holds `id`:1.
function queued(id: string, content = DISK, epoch: string | null = L1): ReplicaCopy {
  let r = loadReplica({
    workspaceWindow: true, draft: false, editableText: true, content, authorityEpoch: epoch, authorityVersion: 1, mtimeNs: "2000", maxEditableBytes: 2 * LIMIT,
  }, id);
  r = applyLocalTransaction(r, ChangeSet.of({ from: 0, insert: "X" }, content.length)).replica;
  return serializeForRecovery(r);
}

/// X: the copy a closed page left at A, `x`:1 queued over DISK at version 1 of L1, under x's protected key, its lineage covering its queue unless told otherwise.
function plantX(over: { copy?: ReplicaCopy; lineage?: Array<{ id: string; upTo: number }>; unverifiedLost?: LostRef[] } = {}): string {
  return plantReplica({ path: A, id: "x", copy: over.copy ?? queued("x"), lineage: over.lineage ?? [{ id: "x", upTo: 1 }], unverifiedLost: over.unverifiedLost });
}

function pumped(): Promise<Page> {
  return openPage(manager, "b", { sync: true });
}

/// A tab of A that is opening, as an open makes one: nothing read yet.
function openingTab(p: Page, id = "t1"): FileTab {
  return p.harness.fileTab({ id, path: A, content: "", saved: "", savedMtime: null, savedMtimeNs: null, loading: true, mode: "source" });
}

/// A tab of A that shows DISK, loaded before replica sync was on.
function loadedTab(p: Page, id = "t1"): FileTab {
  return p.harness.fileTab({ id, path: A, content: DISK, saved: DISK, mode: "source" });
}

/// A page with an opening tab t1 of A.
async function opening(): Promise<Page> {
  const p = await pumped();
  p.harness.resetLayout([openingTab(p)]);
  await settle(p);
  return p;
}

function tab(p: Page, id = "t1"): FileTab {
  const t = p.harness.readTab(id);
  if (!t) throw new Error(`no tab ${id}`);
  return t;
}

/// Reloads tab `id` from a read that finds no file at its path.
function reload404(p: Page, id = "t1"): Promise<void> {
  vi.spyOn(p.client.api, "readStream").mockRejectedValue(new p.client.ApiError(404, "not found"));
  return p.tabs.reloadTabFromDisk(id);
}

async function load404(p: Page, id = "t1"): Promise<void> {
  await reload404(p, id);
  await settle(p);
}

/// Holds back this page's grant of `id`'s name until the returned step lets it go, as a browser that runs the grant's task late.
function grantLate(p: Page, id: string): () => void {
  let letGo!: () => void;
  p.faults.late = { names: (n) => n === name(id), until: new Promise<void>((resolve) => (letGo = resolve)) };
  return letGo;
}

function name(id: string): string {
  return `chan:copy:${id}`;
}

function moved(from: string, to: string, done: boolean, intent = AWAY): Record<string, unknown> {
  return { type: "moved", from, to, epoch: L1, intent_id: intent, done };
}

/// What a document socket dialed: its path and attach identity, and how many pushes it carried.
function dialOf(s: DocSocket) {
  return { path: s.param("path"), client: s.param("client"), epoch: s.param("epoch"), version: s.param("version"), snapshot: s.param("snapshot"), pushes: s.pushes().length };
}

function dials(p: Page) {
  return p.sync!.docSockets.map(dialOf);
}

/// The lookup a cold load of X dials first: at A, attach-only, under x at version 1 of L1.
const LOOKUP = { path: A, client: "x", epoch: L1, version: "1", snapshot: null, pushes: 0 };

/// Each push a socket carried, as its updates' `client:seq`.
function pushed(s: DocSocket | undefined): string[][] {
  return s === undefined ? [] : s.pushes().map((f) => f.updates.map((u) => `${u.clientID}:${u.seq}`));
}

/// Tab t1's hub as a test reads it, or null where it has none.
function hubText(p: Page): string | null {
  return p.tabDocs.hubFor("t1")?.text() ?? null;
}

/// The texts tab t1 is offered.
function offered(p: Page): string[] {
  return p.offers.copyOffers(tab(p).tabLifetimeId).map((o) => o.text);
}

describe("a cold load whose read finds no file follows the file from a closed page's copy", () => {
  test("to the path the file moved to: the lookup at its old path under the copy's identity, the redirect, and the copy's edit pushed there", async () => {
    plantX();
    const p = await opening();
    const docSync = vi.spyOn(p.client.api, "docSync").mockImplementation(() => new Promise(() => {}));
    const before = p.tabs.renamesFollowed("t1");
    await load404(p);
    expect(dials(p)).toEqual([LOOKUP]);

    // A Save while the lookup is out says where the file is is not known yet, and sends nothing.
    const lookup = p.sync!.lastDocSocket();
    const saved = await p.tabDocs.pumpFor("t1")?.save();
    await settle(p);
    const save = { saved, dials: dials(p), posts: docSync.mock.calls.length };
    lookup.deliver(hello(), moved(A, B, true));
    await settle(p);
    const probe = dials(p)[1];
    p.sync!.lastDocSocket().deliver(hello(), resume(1, L1));
    await settle(p);
    const t = tab(p);
    const hub = p.tabDocs.hubFor("t1");
    const r = hub?.replica();

    expect({
      save,
      probe,
      tab: { path: t.path, renames: p.tabs.renamesFollowed("t1") - before, loading: t.loading, missing: t.fileMissing },
      hub: { text: hub?.text(), budget: hub?.budget },
      allocator: { isCopyId: r?.clientId === p.copies.copyFieldsOf(t.tabLifetimeId).copyId, notX: r?.clientId !== "x", nextSeq: r?.nextSeq },
      holder: manager.holder(name("x")),
      offered: offered(p),
      pushedAtB: pushed(p.sync!.docSockets[1]),
    }).toEqual({
      save: { saved: "moving", dials: [LOOKUP], posts: 0 },
      probe: { path: B, client: "x", epoch: L1, version: "1", snapshot: null, pushes: 0 },
      tab: { path: B, renames: 1, loading: false, missing: null },
      hub: { text: `X${DISK}`, budget: LIMIT },
      allocator: { isCopyId: true, notX: true, nextSeq: 1 },
      holder: "b",
      offered: [],
      pushedAtB: [["x:1"]],
    });
  });

  test("at its own path when the lookup resumes there: the tab stays, not missing, and the copy's edit is pushed on that socket", async () => {
    plantX();
    const p = await opening();
    await load404(p);
    const lookup = p.sync!.docSockets[0];
    lookup?.deliver(hello(), resume(1, L1));
    await settle(p);
    const t = tab(p);

    expect({
      dials: p.sync!.docSockets.map((s) => s.param("path")),
      tab: { path: t.path, missing: t.fileMissing },
      reading: { missing: p.tabDocs.replicaReadingOf(t)?.missing, stop: p.tabDocs.replicaReadingOf(t)?.stop },
      hub: hubText(p),
      pushed: pushed(lookup),
    }).toEqual({
      dials: [A],
      tab: { path: A, missing: null },
      reading: { missing: false, stop: null },
      hub: `X${DISK}`,
      pushed: [["x:1"]],
    });
  });

  test("to missing, its text kept, when the lookup is refused and the file proves gone: the GET finds none and the fresh attach is refused too", async () => {
    plantX();
    const p = await opening();
    vi.spyOn(p.client.api, "probeFile").mockResolvedValue("absent");
    await load404(p);
    p.sync!.docSockets[0]?.deliver(hello(), errorFrame("attach-failed"));
    await settle(p);
    p.sync!.docSockets[1]?.deliver(hello(), errorFrame("attach-failed"));
    await settle(p);
    const reading = p.tabDocs.replicaReadingOf(tab(p));

    expect({
      dials: p.sync!.docSockets.map((s) => s.param("path")),
      reading: { missing: reading?.missing, stop: reading?.stop },
      hub: hubText(p),
    }).toEqual({
      dials: [A, A],
      reading: { missing: true, stop: null },
      hub: `X${DISK}`,
    });
  });

  test("restoring the copy with its lineage: numbers its lineage names past its queue come back as unproved retirements", async () => {
    plantX({ lineage: [{ id: "x", upTo: 3 }] });
    const p = await opening();
    // The spent record the bound pump would prove at once is refused, so the retirement the restore made stays to be read.
    const watch = watchStorage(manager);
    watch.writeFault = (key) => (key === "chan:recovery-spent:x" ? new DOMException("the store is full", "QuotaExceededError") : undefined);
    await load404(p);
    const r = p.tabDocs.hubFor("t1")?.replica();

    expect({ dials: dials(p), retired: r === undefined ? null : p.replica.unprovedRetirements(r) }).toEqual({
      dials: [LOOKUP],
      retired: [{ id: "x", upTo: 3 }],
    });
  });

  test("restoring a copy that carries a loss: the bound replica distrusts the lost run, its spent record is proved under the claim's hold, and the lookup asks for a snapshot", async () => {
    plantX({ unverifiedLost: [{ id: "x", key: null, gen: null }] });
    const p = await opening();
    const watch = watchStorage(manager);
    await load404(p);
    const r = p.tabDocs.hubFor("t1")?.replica();
    const spent = localStorage.getItem("chan:recovery-spent:x");

    expect({
      distrusted: r === undefined ? null : [...r.distrusted],
      spent: spent === null ? null : (JSON.parse(spent) as { upTo: number }).upTo,
      spentUnder: watch.ops.find((o) => o.op === "set" && o.key === "chan:recovery-spent:x")?.holder ?? null,
      lookup: dials(p).map((d) => [d.path, d.client, d.snapshot]),
    }).toEqual({
      distrusted: ["x"],
      spent: 1,
      spentUnder: "b",
      lookup: [[A, "x", "1"]],
    });
  });
});

describe("a load whose read finds no file takes today's path", () => {
  // Control: a tab that held text of its own, or a missing state, as the load began is not a cold load, whatever copy is at its path.
  test.each([
    {
      name: "a tab holding the file's text with no hub",
      setup: async (p: Page) => {
        p.harness.resetLayout([loadedTab(p)]);
        await settle(p);
        plantX();
      },
    },
    {
      name: "a tab already missing its file from an earlier read",
      setup: async (p: Page) => {
        p.harness.resetLayout([openingTab(p)]);
        await settle(p);
        await load404(p);
        plantX();
      },
    },
  ])("over $name: missing at once, no socket and no hub", async ({ setup }) => {
    const p = await pumped();
    await setup(p);
    await reload404(p);
    const missing = tab(p).fileMissing !== null;
    await settle(p);

    expect({ missing, dials: dials(p), hub: hubText(p) }).toEqual({ missing: true, dials: [], hub: null });
  });

  // Control: what the claim found is given back to the offers with nothing installed.
  test.each([
    {
      name: "a higher generation of its history is written under another path while its grant is held back",
      fake: false,
      during: async () => {
        plantText({ path: B, id: "x2", keyGen: 2, gen: 2, history: "h-x", text: "moved\n" });
      },
      after: (p: Page, kept: boolean) => ({ missing: tab(p).fileMissing !== null, kept }),
      expected: { missing: true, kept: true },
    },
    {
      name: "its grant comes after the claim's time bound",
      fake: true,
      during: async () => {
        vi.advanceTimersByTime(1_001);
      },
      after: (p: Page) => ({ missing: tab(p).fileMissing !== null, offered: offered(p) }),
      expected: { missing: true, offered: [`X${DISK}`] },
    },
    {
      name: "the tab is closed while its grant is held back",
      fake: false,
      during: async (p: Page, pane: string) => {
        await p.tabs.closeTab(pane, "t1", { force: true });
      },
      after: () => ({ holder: manager.holder(name("x")) }),
      expected: { holder: null },
    },
  ])("when $name", async ({ fake, during, after, expected }) => {
    if (fake) vi.useFakeTimers({ toFake: [...CLOCKS] });
    const xKey = plantX();
    const raw = localStorage.getItem(xKey);
    const p = await pumped();
    const pane = p.harness.resetLayout([openingTab(p)]);
    await settle(p);
    const letGo = grantLate(p, "x");
    const loading = reload404(p);
    await settle(p);
    await during(p, pane.id);
    await settle(p);
    letGo();
    await loading;
    await settle(p);

    expect({ dials: dials(p), hub: hubText(p), ...after(p, localStorage.getItem(xKey) === raw) }).toEqual({ dials: [], hub: null, ...expected });
  });

  // Control: a copy with no hub under the server's write limit builds none.
  test.each([
    {
      name: "text over the write limit in UTF-8 bytes, though not in UTF-16 units",
      plant: () => plantX({ copy: queued("x", "\u00e9".repeat(1_048_577)) }),
    },
    {
      name: "a carriage return, which never decodes",
      plant: () => plantX({ copy: queued("x", "a\r\nb\n") }),
    },
  ])("with $name: no hub, no socket, the tab missing and the copy kept", async ({ plant }) => {
    const xKey = plant();
    const p = await opening();
    await load404(p);

    expect({ dials: dials(p), hub: hubText(p), missing: tab(p).fileMissing !== null, kept: localStorage.getItem(xKey) !== null }).toEqual({
      dials: [],
      hub: null,
      missing: true,
      kept: true,
    });
  });

  // Control: with no one copy the page can claim and stand on, nothing is installed.
  test.each([
    {
      name: "only a text copy is at the path",
      plant: () => {
        plantText({ path: A, id: "t", keyGen: null, text: `X${DISK}`, lineage: [{ id: "t", upTo: 1 }] });
      },
      after: async () => ({}),
      expected: {},
    },
    {
      name: "full copies of two histories are at the path",
      plant: () => {
        plantX();
        plantReplica({ path: A, id: "y", copy: queued("y"), lineage: [{ id: "y", upTo: 1 }] });
      },
      after: async () => ({}),
      expected: {},
    },
    {
      name: "another window holds the copy's id, until it goes",
      plant: () => {
        plantX();
        holdName(manager, "w", name("x"));
      },
      after: async (p: Page) => {
        manager.kill("w");
        await settle(p);
        return { offered: offered(p) };
      },
      expected: { offered: [`X${DISK}`] },
    },
    {
      name: "the copy names no epoch",
      plant: () => {
        plantX({ copy: queued("x", DISK, null) });
      },
      after: async () => ({}),
      expected: {},
    },
  ])("when $name: no socket and the tab missing", async ({ plant, after, expected }) => {
    plant();
    const p = await opening();
    await load404(p);
    const seen = { dials: dials(p), missing: tab(p).fileMissing !== null };

    expect({ ...seen, ...(await after(p)) }).toEqual({ dials: [], missing: true, ...expected });
  });

  // Control: the person's typing while the claim is out keeps the tab's text, and the copy is offered.
  test("when the person types while its grant is held back: no hub and no socket, the typed text kept, the tab missing and the copy offered", async () => {
    plantX();
    const p = await opening();
    const letGo = grantLate(p, "x");
    const loading = reload404(p);
    await settle(p);
    p.tabs.setTabContentByPerson(tab(p), "typed\n");
    await settle(p);
    letGo();
    await loading;
    await settle(p);

    expect({ dials: dials(p), hub: hubText(p), content: tab(p).content, missing: tab(p).fileMissing !== null, offered: offered(p) }).toEqual({
      dials: [],
      hub: null,
      content: "typed\n",
      missing: true,
      offered: [`X${DISK}`],
    });
  });
});

describe("a load whose read finds no file, while a later generation of the copy's history is stored at another path", () => {
  // The copies are scanned before the claim and again under its grant, and each scan must list and read every key: a later generation it missed supersedes the copy, whose queued edit would be sent again. Where either falls short the load takes today's path with nothing installed; with every key listed and read the later generation is seen (control). The later generation is stored before the load, or while the grant is held back.
  test.each([
    { name: "the scan before the claim cannot read that generation's key", pass: "before", fault: "read" },
    { name: "the scan before the claim stops listing keys at that generation's", pass: "before", fault: "walk" },
    { name: "the scan before the claim lists and reads every key (control)", pass: "before", fault: "none" },
    { name: "the scan under the grant cannot read that generation's key", pass: "under", fault: "read" },
    { name: "the scan under the grant stops listing keys at that generation's", pass: "under", fault: "walk" },
    { name: "the scan under the grant lists and reads every key (control)", pass: "under", fault: "none" },
  ])("when $name: no socket, no hub, the tab missing and both keys kept", async ({ pass, fault }) => {
    const xKey = plantX();
    const xRaw = localStorage.getItem(xKey);
    const p = await opening();
    const watch = watchStorage(manager);
    const letGo = grantLate(p, "x");
    // The later generation, as another page wrote it at B, and the fault that hides it from the scan.
    const storeLater = (): { key: string; raw: string | null } => {
      const key = plantText({ path: B, id: "x2", keyGen: 2, gen: 2, history: "h-x", text: "latest\n" });
      const raw = localStorage.getItem(key);
      if (fault === "read") watch.readFault = (k) => k === key;
      if (fault === "walk") watch.keyFault = (k) => k === key;
      return { key, raw };
    };
    let stored = pass === "before" ? storeLater() : null;
    const loading = reload404(p);
    await settle(p);
    // A scan that falls short before the claim asks for no grant: the load ends at once.
    const waited = { loading: tab(p).loading, missing: tab(p).fileMissing !== null };
    if (pass === "under") stored = storeLater();
    letGo();
    await loading;
    await settle(p);
    watch.readFault = null;
    watch.keyFault = null;

    expect({
      waited,
      dials: dials(p),
      hub: hubText(p),
      missing: tab(p).fileMissing !== null,
      kept: { x: localStorage.getItem(xKey) === xRaw, later: stored !== null && localStorage.getItem(stored.key) === stored.raw },
    }).toEqual({
      waited: pass === "before" ? { loading: false, missing: true } : { loading: true, missing: false },
      dials: [],
      hub: null,
      missing: true,
      kept: { x: true, later: true },
    });
  });
});
