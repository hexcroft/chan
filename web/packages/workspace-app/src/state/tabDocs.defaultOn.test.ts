// @vitest-environment jsdom
//
// Live sync is what a load of eligible text gets with nothing stored: a pump is the tab's one writer. `chan.docsync` stored as off is the page's way out, asked once as a load starts: the tab that load leaves is legacy, dials nothing and saves by whole-text writes, and nothing but its next load changes that. `chan.replica` and `chan.replica.sync`, which a page may still have stored, are read by nothing. Through the real tab, registry and sync modules, with the document socket a fake behind the transport's factory, the sync route a stub of `api.docSync`, and each load's turn at its path and its allocator lease recorded as they are taken.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");
/// The path of each turn a load took among its path's loads, and the id of each allocator a load leased.
const taken = vi.hoisted(() => ({ turns: [] as string[], leases: [] as string[] }));
vi.mock("./recoveryOffers.svelte", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./recoveryOffers.svelte")>();
  return {
    ...actual,
    beginLoadSlot: (...args: Parameters<typeof actual.beginLoadSlot>) => {
      taken.turns.push(args[3]);
      return actual.beginLoadSlot(...args);
    },
  };
});
vi.mock("./recoveryCopies.svelte", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./recoveryCopies.svelte")>();
  return {
    ...actual,
    leaseAllocator: (...args: Parameters<typeof actual.leaseAllocator>) => {
      const lease = actual.leaseAllocator(...args);
      taken.leases.push(lease.id);
      return lease;
    },
  };
});

import "./docSyncReplica.svelte";
import { flushFrame, hello, resume } from "../__tests__/replicaPump";
import { answer, blank, docSockets, goLive, installDocSockets, L1, lastDocSocket, load, PATH, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import type { FileResponse } from "../api/types";
import { WS_RETRY_MIN_MS } from "./replica/pump";
import { hubFor, pumpFor, replicaReading, resetTabDocsForTests, tabDocFor } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, reloadTabFromDisk, saveTab, setTabContentByPerson } from "./tabs.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "the-tab";
const OTHER = "other-tab";
const PUMPED = { doc: "hub", pump: true, reading: true };
const LEGACY = { doc: "legacy", pump: false, reading: false };

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  taken.turns.length = 0;
  taken.leases.length = 0;
  installDocSockets();
});

afterEach(async () => {
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  vi.useRealTimers();
});

/// What holds the tab's text: its entry (a hub, "legacy" or none), whether a pump is bound to it, and whether it has a pump's reading.
function kind(id = TAB) {
  const doc = tabDocFor(id);
  return { doc: doc === undefined || doc === "legacy" ? doc : "hub", pump: pumpFor(id) !== undefined, reading: replicaReading(id) !== null };
}

/// An edit of the person's, read by a pump at the end of the turn.
async function edit(text: string, id = TAB): Promise<void> {
  expect(setTabContentByPerson(readTab(id)!, text)).toBe("applied");
  await turns();
}

/// A Reload of the tab whose read waits for `answer`.
function reloadWithReadOut(): { loading: Promise<unknown>; answer(content: string): void } {
  let resolve: (r: FileResponse) => void = () => {};
  vi.spyOn(api, "readStream").mockReturnValue(new Promise<FileResponse>((r) => (resolve = r)));
  return { loading: reloadTabFromDisk(TAB), answer: (content) => resolve(answer(PATH, content)) };
}

/// Every whole-text write and every exchange on the sync route from here on.
function writers() {
  const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000" });
  const sync = vi.spyOn(api, "docSync").mockResolvedValue({ status: 200, body: { frames: [hello(), resume(1, L1), flushFrame(false)] } });
  return {
    writes: () => write.mock.calls.map((call) => [call[0], call[1]]),
    flushes: () => sync.mock.calls.map((call) => (call[0] as { flush?: boolean }).flush),
  };
}

describe("a load of eligible text with nothing stored", () => {
  test("binds a pump that dials the document socket, and the tab's edit and Save go out by that pump, never as a whole-text write", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    expect({ ...kind(), sockets: docSockets.length, turns: taken.turns, leased: taken.leases.length }).toEqual({ ...PUMPED, sockets: 1, turns: [PATH], leased: 1 });
    goLive();
    const out = writers();

    await edit("hello!\n");
    const pushes = lastDocSocket().pushes().length;
    await saveTab(readTab(TAB)!);

    expect({ pushes, writes: out.writes(), flushes: out.flushes() }).toEqual({ pushes: 1, writes: [], flushes: [true] });
  });

  test.each([
    ["0", "0"],
    ["off", "off"],
    ["false", "false"],
    ["1", "0"],
    ["0", "1"],
  ])("`chan.replica` stored as %s and `chan.replica.sync` as %s are read by nothing: the load binds a pump all the same", async (replica, sync) => {
    localStorage.setItem("chan.replica", replica);
    localStorage.setItem("chan.replica.sync", sync);
    resetLayout([blank(TAB)]);

    await load(TAB, "hello\n");

    expect({ ...kind(), sockets: docSockets.length }).toEqual({ ...PUMPED, sockets: 1 });
  });
});

describe("a load in a page that has opted out of live sync", () => {
  beforeEach(() => {
    // What a page that once turned live sync on by hand may still hold.
    localStorage.setItem("chan.replica", "1");
    localStorage.setItem("chan.replica.sync", "1");
  });

  test.each(["0", "off", "false"])("`chan.docsync` stored as %s leaves a legacy tab that takes no turn and no allocator, dials nothing, and saves by one whole-text write", async (stored) => {
    localStorage.setItem("chan.docsync", stored);
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    const out = writers();

    await edit("hello!\n");
    await saveTab(readTab(TAB)!);

    expect({ ...kind(), turns: taken.turns, leases: taken.leases, sockets: docSockets.length, writes: out.writes(), flushes: out.flushes(), saved: readTab(TAB)!.saved }).toEqual({
      ...LEGACY, turns: [], leases: [], sockets: 0, writes: [[PATH, "hello!\n"]], flushes: [], saved: "hello!\n",
    });
  });

  test("the tab stays legacy once the page no longer opts out, a transport comes back, and a pumped tab of the same file attaches and reconnects: it still saves by a whole-text write, and only its next load gives it a pump", async () => {
    localStorage.setItem("chan.docsync", "0");
    resetLayout([blank(TAB), blank(OTHER)]);
    await load(TAB, "hello\n");
    const loaded = kind();

    localStorage.removeItem("chan.docsync");
    const optedIn = kind();
    window.dispatchEvent(new Event("online"));
    document.dispatchEvent(new Event("visibilitychange"));
    await vi.advanceTimersByTimeAsync(60_000);
    const woken = { ...kind(), sockets: docSockets.length };
    await load(OTHER, "hello\n");
    goLive();
    await turns();
    const attached = { ...kind(), other: kind(OTHER), sockets: docSockets.length };
    lastDocSocket().onclose?.({ code: 1006 });
    await vi.advanceTimersByTimeAsync(WS_RETRY_MIN_MS);
    goLive();
    await turns();
    const reconnected = { ...kind(), sockets: docSockets.length };
    const out = writers();
    await edit("hello!\n");
    await saveTab(readTab(TAB)!);
    const saved = { ...kind(), writes: out.writes(), flushes: out.flushes() };
    await load(TAB, "hello!\n");

    expect({ loaded, optedIn, woken, attached, reconnected, saved, reloaded: kind() }).toEqual({
      loaded: LEGACY,
      optedIn: LEGACY,
      woken: { ...LEGACY, sockets: 0 },
      attached: { ...LEGACY, other: PUMPED, sockets: 1 },
      reconnected: { ...LEGACY, sockets: 2 },
      saved: { ...LEGACY, writes: [[PATH, "hello!\n"]], flushes: [] },
      reloaded: PUMPED,
    });
  });
});

describe("a change of `chan.docsync` while a load's read is out", () => {
  test("opting out changes nothing of that load: it took its turn as it started, and installs a pump that numbers under the allocator it leased; the next load is legacy", async () => {
    resetLayout([blank(TAB)]);
    const read = reloadWithReadOut();
    await turns();
    const started = { turns: [...taken.turns], leases: taken.leases.length };

    localStorage.setItem("chan.docsync", "0");
    read.answer("hello\n");
    await read.loading;
    await turns();
    const installed = { ...kind(), turns: [...taken.turns], leases: taken.leases.length, numbersUnderItsLease: hubFor(TAB)?.replica().clientId === taken.leases[0] };
    await load(TAB, "hello\n");

    expect({ started, installed, next: { ...kind(), turns: taken.turns, leases: taken.leases.length } }).toEqual({
      started: { turns: [PATH], leases: 0 },
      installed: { ...PUMPED, turns: [PATH], leases: 1, numbersUnderItsLease: true },
      next: { ...LEGACY, turns: [PATH], leases: 1 },
    });
  });

  test("opting in changes nothing of that load: it took no turn and leased no allocator, and leaves a legacy tab with no pump; the next load binds one", async () => {
    localStorage.setItem("chan.replica", "1");
    localStorage.setItem("chan.replica.sync", "1");
    localStorage.setItem("chan.docsync", "0");
    resetLayout([blank(TAB)]);
    const read = reloadWithReadOut();
    await turns();

    localStorage.removeItem("chan.docsync");
    read.answer("hello\n");
    await read.loading;
    await turns();
    const installed = { ...kind(), turns: [...taken.turns], leases: [...taken.leases], sockets: docSockets.length };
    await load(TAB, "hello\n");

    expect({ installed, next: { ...kind(), turns: taken.turns, leases: taken.leases.length, sockets: docSockets.length } }).toEqual({
      installed: { ...LEGACY, turns: [], leases: [], sockets: 0 },
      next: { ...PUMPED, turns: [PATH], leases: 1, sockets: 1 },
    });
  });
});
