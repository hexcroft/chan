// @vitest-environment jsdom
//
// The copies of a cold load: a tab whose read found no file, restored from the one full replica copy a closed page left at its path, keeps that copy until its file is proved. The first copy the load writes names the claimed copy in `preds`, at its generation: the lease's commit holds back its write until the claimed copy is adopted. The restored tab reads unchecked from its binding, so its text is not settled while the lookup waits, redials after a busy answer or its deadline, or follows a redirect whose probe is out: the tracking effect never removes the claimed copy under its own hold, the tab holds unsaved text, and a write that storage refuses leaves the claimed copy for the next load. Only a successor of the tab's own that names it and reads back takes the claimed copy's place, and only then is its name let go. An answer at the path that the engine takes settles the tab.
//
// The claimed copy is the one a closed page really leaves: a clean pumped tab whose file was deleted and proved gone, whose halted pump stored the replica whole under its protected key, with nothing queued, asked or retired, before that page went. Each page is loaded through `openPage` with pumped loads on: the real tab, registry, offers, sync module and pump over one FakeLockManager and the jsdom localStorage, watched through `watchStorage`, with the page's own document socket doubles. The restoring page runs on fake Date and timers, so the copy's write debounce runs only when a test lets time pass.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { copyIdOf, DISK, PATH, pumpedPage, queuedCopy, TAB, tabOf } from "../__tests__/pumpedPage";
import { closePages, copyPath, openPage, plantReplica, settle, stored, unload, watchStorage, type Page, type StorageWatch } from "../__tests__/recoveryHarness";
import { errorFrame, hello, L1, resume } from "../__tests__/replicaPump";
import type { DocSocket } from "../__tests__/replicaSync";
import { copyKey, parseCopyKey } from "./recoveryCodec";
import type { FileTab } from "./tabs.svelte";

const A = PATH;
const B = "notes/b.md";
const AWAY = "4d".repeat(16);
/// The clocks the restoring page runs on: Date and the timers, never the microtasks lock grants run on.
const CLOCKS = ["Date", "setTimeout", "clearTimeout", "setInterval", "clearInterval"] as const;
/// The copy's write debounce.
const DEBOUNCE_MS = 500;
/// How long a follow's attach-only dial waits for an answer.
const DEADLINE_MS = 8_000;
/// The follow's backoff before its next dial.
const RETRY_MS = 1_000;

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

function name(id: string): string {
  return `chan:copy:${id}`;
}

/// The protected key of `id`'s copy at `path`.
function keyAt(path: string, id: string): string {
  return copyKey(copyPath(path), id, null);
}

function moved(from: string, to: string, done: boolean, intent = AWAY): Record<string, unknown> {
  return { type: "moved", from, to, epoch: L1, intent_id: intent, done };
}

/// X: the copy a closed page left at A, its id, key and bytes.
interface Left {
  readonly id: string;
  readonly key: string;
  readonly raw: string;
}

/// A page whose clean pumped tab of A is live at version 1 of L1 has its file deleted: the server's `removed`, a files route that finds none and a refused attach prove it gone, the halted pump stores its replica whole, and the page goes. What it left is checked to be inert: DISK at version 1 of L1 under the page's own id, with nothing queued, asked, reset or retired.
async function missingCopy(): Promise<Left> {
  const a = await pumpedPage(manager, "a");
  a.sync!.goLive();
  await settle(a);
  await a.sync!.proveGone(TAB, () => a.sync!.lastDocSocket().deliver({ type: "removed" }), () => settle(a));
  const missing = a.tabDocs.replicaReadingOf(tabOf(a))?.missing;
  const id = copyIdOf(a);
  const key = keyAt(A, id);
  unload(manager, a);
  const raw = localStorage.getItem(key);
  const v = stored(key);
  const copy = v?.copy as Record<string, unknown> | undefined;
  expect({
    missing,
    keys: Object.keys(localStorage).filter((k) => k.startsWith("chan:recovery")),
    x: { kind: v?.kind, lock: v?.lock, lineage: v?.lineage, unverifiedLost: v?.unverifiedLost },
    copy: {
      clientId: copy?.clientId, base: copy?.base, synced: copy?.synced, queue: copy?.queue, question: copy?.question,
      pendingReset: copy?.pendingReset, poisoned: copy?.poisoned, held: Object.keys((copy?.held ?? {}) as object),
    },
  }).toEqual({
    missing: true,
    keys: [key],
    x: { kind: "replica", lock: true, lineage: [], unverifiedLost: [] },
    copy: { clientId: id, base: { epoch: L1, version: 1 }, synced: DISK, queue: [], question: null, pendingReset: false, poisoned: false, held: [id] },
  });
  return { id, key, raw: raw! };
}

/// A tab of A that is opening, as an open makes one: nothing read yet.
function openingTab(p: Page): FileTab {
  return p.harness.fileTab({ id: TAB, path: A, content: "", saved: "", savedMtime: null, savedMtimeNs: null, loading: true, mode: "source" });
}

/// A page of window `client` with replica sync on and an opening tab of A.
async function opening(client: string): Promise<Page> {
  const p = await openPage(manager, client, { sync: true });
  p.harness.resetLayout([openingTab(p)]);
  await settle(p);
  return p;
}

/// Loads the tab from a read that finds no file at A.
async function load404(p: Page): Promise<void> {
  vi.spyOn(p.client.api, "readStream").mockRejectedValue(new p.client.ApiError(404, "not found"));
  await p.tabs.reloadTabFromDisk(TAB);
}

/// Refuses every write of a recovery copy, as a full store does.
function refuseCopies(watch: StorageWatch): void {
  watch.writeFault = (key) => (key.startsWith("chan:recovery:") ? new DOMException("the store is full", "QuotaExceededError") : undefined);
}

/// Holds back this page's grant of every copy name but `id`'s until the returned step lets it go: the allocator the load leases among them.
function holdOtherNames(p: Page, id: string): () => void {
  let letGo!: () => void;
  p.faults.late = { names: (n) => n.startsWith("chan:copy:") && n !== name(id), until: new Promise<void>((resolve) => (letGo = resolve)) };
  return letGo;
}

function unchecked(p: Page): boolean | undefined {
  return p.tabDocs.replicaReadingOf(tabOf(p))?.unchecked;
}

/// Where each document socket of the page dialed.
function dialed(p: Page): Array<string | null> {
  return p.sync!.docSockets.map((s) => s.param("path"));
}

interface Restored {
  readonly b: Page;
  readonly x: Left;
  readonly watch: StorageWatch;
  readonly lookup: DocSocket;
}

/// X restored by a cold load of A in page b, with every recovery copy write refused, the allocator the load leases granted at once: the lookup at A is out and silent.
async function restored(): Promise<Restored> {
  const x = await missingCopy();
  vi.useFakeTimers({ toFake: [...CLOCKS] });
  const b = await opening("b");
  const watch = watchStorage(manager);
  refuseCopies(watch);
  await load404(b);
  await settle(b);
  return { b, x, watch, lookup: b.sync!.lastDocSocket() };
}

/// X restored by a cold load of A in page b with every recovery copy write refused from binding through the rewrite the grant of the leased allocator asks for, that grant let go only after the load; the page's effects run while the lookup is silent, and again once it answered busy.
async function restoredThroughBusy(): Promise<Restored> {
  const x = await missingCopy();
  vi.useFakeTimers({ toFake: [...CLOCKS] });
  const b = await opening("b");
  const watch = watchStorage(manager);
  refuseCopies(watch);
  const letGo = holdOtherNames(b, x.id);
  await load404(b);
  await settle(b);
  letGo();
  await settle(b);
  const lookup = b.sync!.lastDocSocket();
  await settle(b);
  lookup.deliver(hello(), errorFrame("path-busy"));
  await settle(b);
  return { b, x, watch, lookup };
}

describe("a cold load's first copy", () => {
  test("names the claimed copy at its generation in `preds`, written while the claimed copy is still stored", async () => {
    const xKey = plantReplica({ path: A, id: "x", copy: queuedCopy("x"), lineage: [{ id: "x", upTo: 1 }] });
    const b = await opening("b");
    const watch = watchStorage(manager);
    holdOtherNames(b, "x");
    await load404(b);
    await settle(b);
    const copies = watch.ops.filter((o) => o.key.startsWith("chan:recovery:"));
    const first = copies.findIndex((o) => o.op === "set");
    const write = copies[first];
    const value = write?.value === undefined ? null : (JSON.parse(write.value) as { id: unknown; preds: unknown });

    expect({
      under: value?.id === copyIdOf(b) && parseCopyKey(write!.key)?.id === copyIdOf(b),
      preds: value?.preds,
      xRemovedBefore: copies.slice(0, Math.max(first, 0)).some((o) => o.op === "remove" && o.key === xKey),
    }).toEqual({
      under: true,
      preds: [{ key: xKey, gen: 1 }],
      xRemovedBefore: false,
    });
  });
});

describe("a cold-restored tab whose file is not proved", () => {
  test("keeps the claimed copy and its name while its lookup is silent and then busy with every write refused: the tab unchecked, holding unsaved text", async () => {
    const { b, x } = await restoredThroughBusy();

    expect({
      x: localStorage.getItem(x.key) === x.raw,
      holder: manager.holder(name(x.id)),
      unchecked: unchecked(b),
      unsaved: b.tabs.holdsUnsavedText(tabOf(b)),
    }).toEqual({ x: true, holder: "b", unchecked: true, unsaved: true });
  });

  test("leaves the claimed copy to the next load when the page is lost with every write refused: that load's hub holds its text", async () => {
    const { b } = await restoredThroughBusy();
    unload(manager, b);
    const c = await opening("c");
    await load404(c);
    await settle(c);

    expect({ hub: c.tabDocs.hubFor(TAB)?.text() ?? null, missing: tabOf(c).fileMissing }).toEqual({ hub: DISK, missing: null });
  });

  test("lets the claimed copy go only after a successor of its own names it and reads back, and its name only after that", async () => {
    const { b, x, watch } = await restoredThroughBusy();
    watch.writeFault = null;
    const from = watch.ops.length;
    await vi.advanceTimersByTimeAsync(DEBOUNCE_MS);
    await settle(b);
    const f = keyAt(A, copyIdOf(b));
    const names: Record<string, string> = { [x.key]: "X", [f]: "F" };
    const copies = watch.ops.slice(from).filter((o) => o.key.startsWith("chan:recovery:"));
    const written = copies.find((o) => o.op === "set" && o.key === f)?.value;

    expect({
      ops: copies.map((o) => `${o.op} ${names[o.key] ?? o.key} ${o.holder}`),
      successor: { preds: stored(f)?.preds, stored: written !== undefined && localStorage.getItem(f) === written },
      x: localStorage.getItem(x.key),
      holder: manager.holder(name(x.id)),
    }).toEqual({
      ops: ["set F b", "remove X b"],
      successor: { preds: [{ key: x.key, gen: 1 }], stored: true },
      x: null,
      holder: null,
    });
  });

  test.each([
    {
      name: "is silent past its deadline, and is dialed again",
      answer: async (r: Restored) => {
        await vi.advanceTimersByTimeAsync(DEADLINE_MS);
        await settle(r.b);
        await vi.advanceTimersByTimeAsync(RETRY_MS);
        await settle(r.b);
      },
      dials: [A, A],
    },
    {
      name: "answers busy, and is dialed again",
      answer: async (r: Restored) => {
        r.lookup.deliver(hello(), errorFrame("path-busy"));
        await settle(r.b);
        await vi.advanceTimersByTimeAsync(RETRY_MS);
        await settle(r.b);
      },
      dials: [A, A],
    },
    {
      name: "redirects to another path, whose probe is not answered",
      answer: async (r: Restored) => {
        r.lookup.deliver(hello(), moved(A, B, true));
        await settle(r.b);
      },
      dials: [A, B],
    },
  ])("stays unchecked when its lookup $name: the tab holds unsaved text and the claimed copy stays", async ({ answer, dials }) => {
    const r = await restored();
    await answer(r);

    expect({
      dials: dialed(r.b),
      unchecked: unchecked(r.b),
      unsaved: r.b.tabs.holdsUnsavedText(tabOf(r.b)),
      x: localStorage.getItem(r.x.key) === r.x.raw,
    }).toEqual({ dials, unchecked: true, unsaved: true, x: true });
  });

  // Control: an answer at the path that the engine takes settles the tab.
  test("is settled once its lookup resumes at the path", async () => {
    const { b, lookup } = await restored();
    lookup.deliver(hello(), resume(1, L1));
    await settle(b);

    expect({ dials: dialed(b), unchecked: unchecked(b) }).toEqual({ dials: [A], unchecked: false });
  });
});
