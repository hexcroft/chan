// @vitest-environment jsdom
//
// A hub exists only with a pump bound to it, so a page with no sync module registered has none: a load of eligible text there leaves a legacy tab, which takes no turn at its path and no allocator, dials nothing, and saves by whole-text writes. A hub a pumped load left is let go by the tab's next load once the sync module is gone. Through the real tab and registry modules, with the sync module's registration taken away and put back around each test, the document socket a fake behind the transport's factory, and each load's turn at its path and its allocator lease recorded as they are taken.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("./caretIndex");
/// The path of each turn a load took among its path's loads, the id of each allocator a load leased, and the factory the sync module registered as it loaded.
const taken = vi.hoisted(() => ({ turns: [] as string[], leases: [] as string[], sync: null as unknown }));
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
vi.mock("./tabDocs.svelte", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./tabDocs.svelte")>();
  return {
    ...actual,
    configureReplicaSync: (...args: Parameters<typeof actual.configureReplicaSync>) => {
      if (args[0] !== null) taken.sync = args[0];
      actual.configureReplicaSync(...args);
    },
  };
});

import "./docSyncReplica.svelte";
import { blank, docSockets, goLive, installDocSockets, load, PATH, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setFetchImpl, setSocketFactory } from "../api/transport";
import { configureReplicaSync, pumpFor, replicaReading, resetTabDocsForTests, tabDocFor, type ReplicaSync } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, keepTabText, saveTab, setTabContentByPerson } from "./tabs.svelte";

// jsdom has no layout; CodeMirror measures text at each frame.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "the-tab";
const SIB = "sibling-tab";
const PUMPED = { doc: "hub", pump: true, reading: true };
const LEGACY = { doc: "legacy", pump: false, reading: false };

/// Every request the page sent past the stubbed read and write.
let fetched: string[] = [];

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  taken.turns.length = 0;
  taken.leases.length = 0;
  fetched = [];
  setFetchImpl(async (input) => {
    fetched.push(String(input));
    throw new TypeError("offline");
  });
  installDocSockets();
});

afterEach(async () => {
  resetTabDocsForTests();
  configureReplicaSync(taken.sync as ReplicaSync);
  setSocketFactory(null);
  setFetchImpl(null);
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

/// Every whole-text write from here on, by path and text.
function writes() {
  const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 3, mtime_ns: "3000" });
  return () => write.mock.calls.map((call) => [call[0], call[1]]);
}

describe("a page with no sync module registered", () => {
  beforeEach(() => configureReplicaSync(null));

  test("a load of eligible text leaves a legacy tab that takes no turn and no allocator, dials nothing, and saves its edit by one whole-text write", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    const loaded = { ...kind(), content: readTab(TAB)!.content };
    const put = writes();

    expect(setTabContentByPerson(readTab(TAB)!, "hello!\r\n")).toBe("applied");
    await turns();
    await saveTab(readTab(TAB)!);

    expect({ loaded, turns: taken.turns, leases: taken.leases, sockets: docSockets.length, syncs: fetched.filter((url) => url.includes("/api/doc/")), writes: put(), saved: readTab(TAB)!.saved }).toEqual({
      loaded: { ...LEGACY, content: "hello\n" },
      turns: [], leases: [], sockets: 0, syncs: [],
      // The text goes as the person wrote it: no hub made its line ends "\n".
      writes: [[PATH, "hello!\r\n"]], saved: "hello!\r\n",
    });
  });

  test("a text kept over the tab's is written as given, as on any legacy tab", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");

    const answered = keepTabText(readTab(TAB)!, "restored\r\n");

    expect({ ...kind(), answered, content: readTab(TAB)!.content }).toEqual({ ...LEGACY, answered: "applied", content: "restored\r\n" });
  });

  test("a save of one tab is mirrored into a clean tab of the same file as that tab's own text", async () => {
    resetLayout([blank(TAB), blank(SIB)]);
    await load(TAB, "hello\n");
    await load(SIB, "hello\n");
    const put = writes();

    expect(setTabContentByPerson(readTab(TAB)!, "hello!\n")).toBe("applied");
    await saveTab(readTab(TAB)!);

    expect({ sibling: kind(SIB), content: readTab(SIB)!.content, saved: readTab(SIB)!.saved, writes: put() })
      .toEqual({ sibling: LEGACY, content: "hello!\n", saved: "hello!\n", writes: [[PATH, "hello!\n"]] });
  });
});

describe("a hub", () => {
  /// Each load of the same eligible text, by what the page holds as it starts, and the kind it leaves.
  const loads: Array<[string, () => void, string, typeof PUMPED]> = [
    ["with the sync module registered and nothing stored", () => {}, "hello\n", PUMPED],
    ["with no sync module registered", () => configureReplicaSync(null), "hello\n", LEGACY],
    ["in a page that has opted out of live sync", () => localStorage.setItem("chan.docsync", "0"), "hello\n", LEGACY],
    ["of text with a carriage return", () => {}, "hello\r\n", LEGACY],
  ];

  test.each(loads)("is left by a load %s exactly where the load bound a pump to it", async (_name, arrange, text, expected) => {
    arrange();
    resetLayout([blank(TAB)]);

    await load(TAB, text);

    expect({ ...kind(), sockets: docSockets.length }).toEqual({ ...expected, sockets: expected.pump ? 1 : 0 });
  });
});

describe("a tab a pumped load left a hub", () => {
  test("reloaded once the page has no sync module, lets the hub and its pump go and is legacy with the file's text, saved by a whole-text write from there", async () => {
    resetLayout([blank(TAB)]);
    await load(TAB, "hello\n");
    const hub = tabDocFor(TAB);
    const before = { ...kind(), sockets: docSockets.length };
    expect(before).toEqual({ ...PUMPED, sockets: 1 });
    goLive();
    await turns();

    configureReplicaSync(null);
    await load(TAB, "hello again\n");
    const after = { ...kind(), retired: typeof hub === "object" && hub.retired, content: readTab(TAB)!.content, sockets: docSockets.length, closed: docSockets[0]?.closed };
    const put = writes();
    expect(setTabContentByPerson(readTab(TAB)!, "hello again!\n")).toBe("applied");
    await saveTab(readTab(TAB)!);

    expect({ after, writes: put(), syncs: fetched.filter((url) => url.includes("/api/doc/")) }).toEqual({
      after: { ...LEGACY, retired: true, content: "hello again\n", sockets: 1, closed: true },
      writes: [[PATH, "hello again!\n"]],
      syncs: [],
    });
  });
});
