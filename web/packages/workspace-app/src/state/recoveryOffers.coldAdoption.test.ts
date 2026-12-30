// @vitest-environment jsdom
//
// The offer-only copy of T a cold load kept before it adopted another file's text U at its path, across the loads that follow: no load's sweep, held offer or late grant claims, resumes or removes it, since no lock protects it, and T is still offered once U settles there. Each leg starts from page b's cold load of A, restored from X (the full replica copy a closed page left), whose lookup met U in another epoch: b kept T as that copy and then installed U. A fresh page loading A, b's own tab reloaded in place, and another window's tab each then take what they may. Where X's removal is refused through b's clean settle, X is left a full copy of T for those loads to resume once b lets its name go: a fresh page's sweep, a reload's takeover of the offer its tab holds, or a late grant soon after a load's sweep. A resumed copy whose queue is empty attaches under the load's own allocator, and the load that resumed it removes it by the ordinary rules. While any such resumed lookup is silent the copy's bytes and the tab's close risk are read, and only then does that lookup answer with U.
//
// Each page is loaded through `openPage` with pumped loads on, over one FakeLockManager and the jsdom localStorage. Every page runs on fake Date and timers from b's load on, so a grant's time since a sweep is the test's to choose.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { CAP, copyIdOf, DISK, hubOf, PATH, pumpedPage, TAB, tabOf } from "../__tests__/pumpedPage";
import { closePages, copyPath, openPage, settle, stored, unload, watchStorage, type Page, type StorageWatch } from "../__tests__/recoveryHarness";
import { hello, L2, snapshot } from "../__tests__/replicaPump";
import type { FileResponse } from "../api/types";
import { copyKey, parseCopyKey } from "./recoveryCodec";
import type { FileTab } from "./tabs.svelte";

const A = PATH;
/// The other file's text at A.
const U = "other\n";
/// The clocks every page runs on from b's load: Date and the timers, never the microtasks lock grants run on.
const CLOCKS = ["Date", "setTimeout", "clearTimeout", "setInterval", "clearInterval"] as const;
/// How soon after a load's sweep a grant still resumes a copy into it.
const LATE_GRANT_MS = 10_000;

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

/// Every stored key, read without `getItem`.
function keysNow(): string[] {
  const keys: string[] = [];
  for (let i = 0; i < localStorage.length; i += 1) keys.push(localStorage.key(i)!);
  return keys;
}

/// X: the copy a closed page left at A, its id, key and bytes.
interface Left {
  readonly id: string;
  readonly key: string;
  readonly raw: string;
}

/// A page whose clean pumped tab of A is live at version 1 of L1 has its file deleted and proved gone; its halted pump stores the replica whole, and the page goes.
async function missingCopy(): Promise<Left> {
  const a = await pumpedPage(manager, "a");
  a.sync!.goLive();
  await settle(a);
  await a.sync!.proveGone(TAB, () => a.sync!.lastDocSocket().deliver({ type: "removed" }), () => settle(a));
  const id = copyIdOf(a);
  const key = copyKey(copyPath(A), id, null);
  unload(manager, a);
  expect({ keys: keysNow().filter((k) => k.startsWith("chan:recovery:")), kind: stored(key)?.kind, lock: stored(key)?.lock }).toEqual({ keys: [key], kind: "replica", lock: true });
  return { id, key, raw: localStorage.getItem(key)! };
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

/// The other file's read at A: U at version 1 of L2.
function readOfU(): FileResponse {
  return { path: A, content: U, mtime: 2, mtime_ns: "2000", authority_version: 1, authority_epoch: L2, writable: true, max_editable_bytes: CAP };
}

/// Loads the page's tab of A from a read of U.
async function loadU(p: Page): Promise<void> {
  vi.spyOn(p.client.api, "readStream").mockResolvedValue(readOfU());
  await p.tabs.reloadTabFromDisk(TAB);
  await settle(p);
}

/// The other file's snapshot of U at A, which the page's newest document socket delivers after its hello.
async function answerU(p: Page): Promise<void> {
  p.sync!.lastDocSocket().deliver(hello(), snapshot(U, 1, "first", "unknown", { path: A }, L2));
  await settle(p);
}

/// The ids each attach of the page went out under.
function attaches(p: Page): Array<string | null> {
  return p.sync!.docSockets.map((s) => s.param("client"));
}

/// How often the page asked for `id`'s name.
function asks(p: Page, id: string): number {
  return p.locks.requests.filter((r) => r.name === name(id)).length;
}

/// The text the page's tab of A is offered from `key`, or null.
function offerOf(p: Page, key: string): string | null {
  return p.offers.copyOffers(tabOf(p).tabLifetimeId).find((o) => o.key === key)?.text ?? null;
}

interface Adopted {
  readonly b: Page;
  readonly x: Left;
  readonly watch: StorageWatch;
  /// The copy b wrote of T before U went in, under an id neither X's nor its allocator's: its key, id and bytes; null where b wrote none.
  readonly o: { readonly key: string; readonly id: string; readonly raw: string } | null;
}

/// Page b's cold load of A restores X with every recovery copy write refused until its lookup answers; the lookup meets U in another epoch, and b installs U, now clean. With `keepX` storage refuses to remove X from then on, so X stays a full copy of T beside the copy b's adoption wrote, while b's superseding copy under its own allocator goes at the clean settle as it would.
async function adopted(keepX: boolean): Promise<Adopted> {
  const x = await missingCopy();
  vi.useFakeTimers({ toFake: [...CLOCKS] });
  const b = await opening("b");
  const watch = watchStorage(manager);
  watch.writeFault = (key) => (key.startsWith("chan:recovery:") ? new DOMException("the store is full", "QuotaExceededError") : undefined);
  vi.spyOn(b.client.api, "readStream").mockRejectedValue(new b.client.ApiError(404, "not found"));
  await b.tabs.reloadTabFromDisk(TAB);
  await settle(b);
  watch.writeFault = null;
  if (keepX) watch.removeFault = (key) => key === x.key;
  const from = watch.ops.length;
  await answerU(b);
  const own = copyIdOf(b);
  const kept = watch.ops.slice(from).find((op) => op.op === "set" && ![x.id, own].includes(parseCopyKey(op.key)?.id ?? own));
  const reading = b.tabDocs.replicaReadingOf(tabOf(b));
  expect({
    hub: hubOf(b).text(),
    settled: { status: reading?.status, unchecked: reading?.unchecked },
    x: localStorage.getItem(x.key) === x.raw,
    own: localStorage.getItem(copyKey(copyPath(A), own, null)),
  }).toEqual({ hub: U, settled: { status: "saved", unchecked: false }, x: keepX, own: null });
  const o = kept === undefined ? null : { key: kept.key, id: parseCopyKey(kept.key)!.id, raw: localStorage.getItem(kept.key) ?? "" };
  return { b, x, watch, o };
}

/// Closes b's tab: its lifetime ends, which tries X's removal once more and lets X's name go.
async function closeB(b: Page): Promise<void> {
  const lifetime = tabOf(b).tabLifetimeId;
  b.harness.resetLayout([]);
  b.copies.endTabLifetime(lifetime);
  await settle(b);
}

/// What became of the copy b kept of T: how often any page asked for its name, how many writes or removals touched its key since `from`, and whether it is stored with its bytes unchanged.
function untouched(s: Adopted, pages: Page[], from = 0): { asked: number; ops: number; same: boolean } {
  const o = s.o;
  if (o === null) return { asked: 0, ops: 0, same: false };
  return {
    asked: pages.reduce((n, p) => n + asks(p, o.id), 0),
    ops: s.watch.ops.slice(from).filter((op) => op.key === o.key).length,
    same: localStorage.getItem(o.key) === o.raw,
  };
}

/// What the page's tab of A is offered: the copy b kept as "O", every other offer by its key, each with its source and text.
function offersOf(p: Page, s: Adopted): string[][] {
  return p.offers.copyOffers(tabOf(p).tabLifetimeId).map((c) => [c.key === s.o?.key ? "O" : c.key, c.source, c.text]);
}

describe("the offer-only copy a cold load kept before adopting another file's text", () => {
  test("is neither claimed, resumed nor removed by a fresh page's load of the path, and is offered there once U settles", async () => {
    const s = await adopted(false);
    const from = s.watch.ops.length;
    unload(manager, s.b);
    const c = await opening("c");
    await loadU(c);
    const loaded = hubOf(c).text();
    await answerU(c);

    expect({ loaded, settled: c.tabDocs.replicaSettled(TAB), copy: untouched(s, [s.b, c], from), offered: offersOf(c, s) }).toEqual({
      loaded: U,
      settled: true,
      copy: { asked: 0, ops: 0, same: true },
      offered: [["O", "loose", DISK]],
    });
  });

  test("stays untouched while a fresh page's sweep resumes the X left beside it, and is offered there once U settles", async () => {
    const s = await adopted(true);
    const from = s.watch.ops.length;
    await closeB(s.b);
    // Only b was refused X's removal.
    s.watch.removeFault = null;
    const left = localStorage.getItem(s.x.key) === s.x.raw;
    unload(manager, s.b);
    const c = await opening("c");
    await loadU(c);
    // The resumed lookup is out and silent.
    const silent = {
      hub: hubOf(c).text(), asks: asks(c, s.x.id), x: localStorage.getItem(s.x.key), attach: attaches(c).at(-1) === copyIdOf(c),
      copy: untouched(s, [s.b, c], from), risk: c.tabs.holdsUnsavedText(tabOf(c)),
    };
    await answerU(c);

    expect({ left, silent, after: { hub: hubOf(c).text(), settled: c.tabDocs.replicaSettled(TAB), x: localStorage.getItem(s.x.key), copy: untouched(s, [s.b, c], from) }, offered: offersOf(c, s) }).toEqual({
      left: true,
      silent: { hub: DISK, asks: 1, x: null, attach: true, copy: { asked: 0, ops: 0, same: true }, risk: false },
      after: { hub: U, settled: true, x: null, copy: { asked: 0, ops: 0, same: true } },
      offered: [["O", "loose", DISK]],
    });
  });

  test("is not taken by the sweep of b's own tab reloaded in place, and is still offered once U settles", async () => {
    const s = await adopted(false);
    const from = s.watch.ops.length;
    await loadU(s.b);
    await answerU(s.b);

    expect({ hub: hubOf(s.b).text(), settled: s.b.tabDocs.replicaSettled(TAB), copy: untouched(s, [s.b], from), offered: offersOf(s.b, s) }).toEqual({
      hub: U,
      settled: true,
      copy: { asked: 0, ops: 0, same: true },
      offered: [["O", "loose", DISK]],
    });
  });

  test("stays untouched while another window's tab reloaded in place takes over its held offer of X and resumes it, and is offered there once U settles", async () => {
    const s = await adopted(true);
    const from = s.watch.ops.length;
    const c = await opening("c");
    await loadU(c);
    const refused = { hub: hubOf(c).text(), asks: asks(c, s.x.id), holder: manager.holder(name(s.x.id)) };
    await answerU(c);
    vi.advanceTimersByTime(LATE_GRANT_MS + 1);
    await closeB(s.b);
    // Only b was refused X's removal.
    s.watch.removeFault = null;
    await settle(c);
    const held = { holder: manager.holder(name(s.x.id)), offered: offerOf(c, s.x.key), hub: hubOf(c).text() };
    const sockets = c.sync!.docSockets.length;
    await loadU(c);
    // The resumed lookup is out and silent.
    const silent = {
      hub: hubOf(c).text(), asks: asks(c, s.x.id), attach: attaches(c).at(-1) === copyIdOf(c), dialed: c.sync!.docSockets.length > sockets,
      copy: untouched(s, [s.b, c], from), risk: c.tabs.holdsUnsavedText(tabOf(c)),
    };
    await answerU(c);

    expect({ refused, held, silent, after: { hub: hubOf(c).text(), settled: c.tabDocs.replicaSettled(TAB), x: localStorage.getItem(s.x.key), copy: untouched(s, [s.b, c], from) }, offered: offersOf(c, s) }).toEqual({
      refused: { hub: U, asks: 2, holder: "b" },
      held: { holder: "c", offered: DISK, hub: U },
      silent: { hub: DISK, asks: 2, attach: true, dialed: true, copy: { asked: 0, ops: 0, same: true }, risk: false },
      after: { hub: U, settled: true, x: null, copy: { asked: 0, ops: 0, same: true } },
      offered: [["O", "loose", DISK]],
    });
  });

  test("stays untouched while another window's untouched tab resumes X on a late grant once b lets X go, and is offered there once U settles", async () => {
    const s = await adopted(true);
    const from = s.watch.ops.length;
    const c = await opening("c");
    await loadU(c);
    const refused = { hub: hubOf(c).text(), asks: asks(c, s.x.id), holder: manager.holder(name(s.x.id)) };
    await answerU(c);
    const sockets = c.sync!.docSockets.length;
    vi.advanceTimersByTime(2_000);
    await closeB(s.b);
    // Only b was refused X's removal.
    s.watch.removeFault = null;
    await settle(c);
    // The late grant's lookup is out and silent.
    const silent = {
      hub: hubOf(c).text(), attach: attaches(c).at(-1) === copyIdOf(c), dialed: c.sync!.docSockets.length > sockets, holder: manager.holder(name(s.x.id)),
      copy: untouched(s, [s.b, c], from), risk: c.tabs.holdsUnsavedText(tabOf(c)),
    };
    await answerU(c);

    expect({ refused, silent, after: { hub: hubOf(c).text(), settled: c.tabDocs.replicaSettled(TAB), x: localStorage.getItem(s.x.key), copy: untouched(s, [s.b, c], from) }, offered: offersOf(c, s) }).toEqual({
      refused: { hub: U, asks: 2, holder: "b" },
      silent: { hub: DISK, attach: true, dialed: true, holder: "c", copy: { asked: 0, ops: 0, same: true }, risk: false },
      after: { hub: U, settled: true, x: null, copy: { asked: 0, ops: 0, same: true } },
      offered: [["O", "loose", DISK]],
    });
  });
});
