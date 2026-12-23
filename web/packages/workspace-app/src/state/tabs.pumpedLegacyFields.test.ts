// @vitest-environment jsdom
//
// A pumped tab's classic fields (its saved text, its version and object) are its load's and say nothing of what its pump holds since, so nothing a pumped tab decides reads them. Its close reading takes its only-copy terms whatever its saved text says, and a Reload from disk answered through the resolve route hands the tab to its pump to attach again, whatever version its classic fields name and whatever a live session kind that keeps a drawing's scene would answer. Each page is a simulated one through the real tab, registry, offers and sync modules, with the server's part played on the page's socket doubles.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { PATH, pumpedPage, tabOf, TAB } from "../__tests__/pumpedPage";
import { closePages, settle, type Page } from "../__tests__/recoveryHarness";
import { L1 } from "../__tests__/replicaPump";
import type { FileResponse } from "../api/types";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

let manager: FakeLockManager;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
});

afterEach(() => {
  closePages();
  vi.restoreAllMocks();
  localStorage.clear();
});

/// A pumped page whose tab holds the file's text, which the server took: its socket is live and the tab reads saved.
async function livePage(): Promise<Page> {
  const p = await pumpedPage(manager, "a");
  p.sync!.goLive();
  await settle(p);
  expect(p.tabDocs.replicaReadingOf(tabOf(p))?.status, "the tab reads saved").toBe("saved");
  return p;
}

describe("a pumped tab's close reading", () => {
  test("takes the only-copy term of a missing file whatever its classic saved text says", async () => {
    const p = await livePage();
    tabOf(p).fileMissing = { path: PATH, fragment: null };
    const withSaved = p.tabs.pumpedTabRisks(tabOf(p));
    tabOf(p).saved = undefined as unknown as string;
    const withoutSaved = p.tabs.pumpedTabRisks(tabOf(p));

    expect({ withSaved: withSaved?.includes("missing-file"), withoutSaved }).toEqual({ withSaved: true, withoutSaved: withSaved });
  });
});

describe("a pumped tab's Reload from disk through the resolve route", () => {
  test("hands the tab to its pump to attach again, whatever version its classic fields name and whatever a kind that keeps a drawing's scene answers", async () => {
    const p = await livePage();
    const tookDisk: string[] = [];
    const keptAsked: string[] = [];
    // A live session kind that would keep the scene it heard for any tab it is asked of.
    p.tabs.registerLiveSessionKind({
      save: async () => "classic",
      release: () => {},
      savePaused: () => false,
      unflushed: () => false,
      fallbackSaved: () => {},
      tookDisk: (id) => void tookDisk.push(id),
      keptPastReload: (id) => (keptAsked.push(id), true),
      tookResolution: () => false,
    });
    // The tab's classic fields name a version past the one the answer is made at.
    tabOf(p).authorityVersion = 9;
    tabOf(p).authorityEpoch = L1;
    const answer: FileResponse = {
      path: PATH, content: "hello\n", mtime: 3, mtime_ns: "3000", authority_version: 2, authority_epoch: L1, writable: true, max_editable_bytes: 2_097_152,
    };
    const resolve = vi.spyOn(p.client.api, "resolveSessionConflict").mockResolvedValue(answer);
    const sockets = p.sync!.docSockets.length;

    await p.tabs.forceReloadFromDisk(TAB);
    await settle(p);

    expect({ resolved: resolve.mock.calls.length, keptAsked, tookDisk, dialed: p.sync!.docSockets.length > sockets }).toEqual({
      resolved: 1, keptAsked: [], tookDisk: [TAB], dialed: true,
    });
  });
});
