// @vitest-environment jsdom
//
// The way out of a pumped tab that waits on another window: Keep my text as a copy keeps T as a copy of its own with the tab's whole lineage, then reloads the tab from its file, giving up the replica that waits; the copy is offered at the path. Where the copy cannot be kept nothing is reloaded and the tab keeps T. A tab that does not wait has nothing to escape.

import { vi } from "vitest";

// The page's lock manager is one window of a FakeLockManager, installed before the registry loads.
const { manager } = await vi.hoisted(async () => {
  const { FakeLockManager } = await import("../__tests__/fakeLocks");
  const manager = new FakeLockManager();
  const inner = manager.client("this-window");
  Object.defineProperty(globalThis.navigator, "locks", { value: { request: inner.request, query: inner.query }, configurable: true });
  return { manager };
});

import { flushSync } from "svelte";
import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { settleLocks } from "../__tests__/fakeLocks";

vi.mock("./caretIndex");

import "./docSyncReplica.svelte";
import { holdName } from "../__tests__/recoveryHarness";
import { installRecovery } from "../__tests__/recoveryStorage";
import { answer, blank, goLive, installDocSockets, load, PATH, turns } from "../__tests__/replicaSync";
import { closeTabsAndForgetKeptDrafts, readTab, resetLayout } from "../__tests__/tabs";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import { parseCopyKey, RECOVERY_PREFIX } from "./recoveryCodec";
import { copyStatus } from "./recoveryCopies.svelte";
import { copyOffers } from "./recoveryOffers.svelte";
import { hubFor, replicaReadingOf, resetTabDocsForTests } from "./tabDocs.svelte";
import { clearRecentlyClosedTabsForTest, keepReplicaTextAsCopy, setTabContentByPerson } from "./tabs.svelte";
import { workspace } from "./workspace.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const TAB = "pumped-tab";

let stop: () => void = () => {};

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  localStorage.setItem("chan.replica", "1");
  localStorage.setItem("chan.replica.sync", "1");
  workspace.info = { root: "/w", label: "w" } as never;
  installDocSockets();
  stop = installRecovery();
  resetLayout([blank(TAB)]);
});

afterEach(async () => {
  stop();
  resetTabDocsForTests();
  setSocketFactory(null);
  vi.restoreAllMocks();
  localStorage.clear();
  clearRecentlyClosedTabsForTest();
  await closeTabsAndForgetKeptDrafts();
  workspace.info = null as never;
  vi.useRealTimers();
});

async function settle(): Promise<void> {
  await turns();
  await settleLocks(10);
  flushSync();
  await turns();
}

/// The tab live over "hello\n" with "hello!\n" pushed and unanswered; then the page's allocator lock is lost while it sits in the back/forward cache and another window takes that name, so the tab waits on that window to prove the lost run spent. The lost allocator.
async function suspended(): Promise<string> {
  await load(TAB, "hello\n");
  await settle();
  goLive();
  await settle();
  expect(setTabContentByPerson(readTab(TAB)!, "hello!\n")).toBe("applied");
  await settle();
  const lost = hubFor(TAB)!.replica().clientId;
  window.dispatchEvent(new PageTransitionEvent("pagehide", { persisted: true }));
  manager.evict("this-window");
  holdName(manager, "other-window", `chan:copy:${lost}`);
  window.dispatchEvent(new PageTransitionEvent("pageshow", { persisted: true }));
  await settle();
  expect(copyStatus(readTab(TAB)!.tabLifetimeId).suspended).toBe(true);
  return lost;
}

interface Kept {
  text: unknown;
  lineage: unknown;
}

/// Every unprotected text copy of PATH, with its lineage.
function escapes(): Kept[] {
  const out: Kept[] = [];
  for (let i = 0; i < localStorage.length; i += 1) {
    const key = localStorage.key(i)!;
    if (!key.startsWith(RECOVERY_PREFIX) || parseCopyKey(key)?.gen === null) continue;
    const v = JSON.parse(localStorage.getItem(key)!) as { kind: string; text?: string; lineage: unknown };
    if (v.kind === "text") out.push({ text: v.text, lineage: v.lineage });
  }
  return out;
}

describe("Keep my text as a copy", () => {
  test("keeps T with the tab's whole lineage, then reloads the tab from its file, and the copy is offered there", async () => {
    const lost = await suspended();
    const lineage = hubFor(TAB)!.replica();
    const ids = [...lineage.held.keys()];
    const read = vi.spyOn(api, "readStream").mockResolvedValue(answer(PATH, "hello\n"));
    read.mockClear();

    const result = keepReplicaTextAsCopy(TAB);
    const kept = escapes().map((c) => ({ text: c.text, lost: (c.lineage as Array<{ id: string; upTo: number }>).find((e) => e.id === lost) }));
    await settle();
    const tab = readTab(TAB)!;

    expect({
      result,
      named: ids.includes(lost),
      kept,
      reads: read.mock.calls.length,
      text: hubFor(TAB)!.text(),
      fresh: hubFor(TAB)!.replica().clientId !== lost,
      suspended: copyStatus(tab.tabLifetimeId).suspended,
      offered: copyOffers(tab.tabLifetimeId).map((o) => o.text),
    }).toEqual({
      result: "kept",
      named: true,
      kept: [{ text: "hello!\n", lost: { id: lost, upTo: 1 } }],
      reads: 1,
      text: "hello\n",
      fresh: true,
      suspended: false,
      offered: ["hello!\n"],
    });
  });

  test("where the copy cannot be kept, reloads nothing and the tab keeps T", async () => {
    await suspended();
    const hub = hubFor(TAB);
    const setItem = Storage.prototype.setItem;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key: string, value: string) {
      if (key.startsWith(RECOVERY_PREFIX)) throw new DOMException("full", "QuotaExceededError");
      return setItem.call(this, key, value);
    });
    const read = vi.spyOn(api, "readStream");
    read.mockClear();

    const result = keepReplicaTextAsCopy(TAB);
    await settle();

    expect({ result, reads: read.mock.calls.length, same: hubFor(TAB) === hub, text: hubFor(TAB)!.text(), escapes: escapes().length })
      .toEqual({ result: "quota", reads: 0, same: true, text: "hello!\n", escapes: 0 });
  });

  test("of a tab that waits on nothing changes nothing", async () => {
    await load(TAB, "hello\n");
    await settle();
    goLive();
    await settle();
    const read = vi.spyOn(api, "readStream");
    read.mockClear();

    expect({ result: keepReplicaTextAsCopy(TAB), reads: read.mock.calls.length, escapes: escapes().length, reading: replicaReadingOf(readTab(TAB)!)?.status })
      .toEqual({ result: "refused", reads: 0, escapes: 0, reading: "saved" });
  });
});
