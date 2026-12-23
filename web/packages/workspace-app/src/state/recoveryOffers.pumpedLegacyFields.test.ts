// @vitest-environment jsdom
//
// The copies offered to a pumped tab are decided by its load and its pump, never by its classic saved text, which is its load's and says nothing of the tab since: a pumped tab that has loaded is offered the copies of its path whatever that field holds, and a write of that field decides nothing again. A classic tab's offers are still decided again when its saved text changes. Each page is a simulated one through the real tab, registry, offers and sync modules.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { DISK, PATH, pumpedPage, tabOf, TAB } from "../__tests__/pumpedPage";
import { closePages, openPage, plantText, settle, storageEvent, type Page } from "../__tests__/recoveryHarness";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

const KEPT = "kept text\n";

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

function offered(p: Page): string[] {
  return p.offers.copyOffers(tabOf(p).tabLifetimeId).map((o) => o.text);
}

/// A pumped page whose tab has loaded DISK and whose socket is live.
async function livePage(): Promise<Page> {
  const p = await pumpedPage(manager, "a");
  p.sync!.goLive();
  await settle(p);
  expect(p.tabDocs.pumpBindingOf(tabOf(p)), "the load bound a pump").not.toBeNull();
  return p;
}

/// A page with no replica sync whose tab of PATH shows DISK, loaded by its classic writer.
async function classicPage(): Promise<Page> {
  const p = await openPage(manager, "a");
  p.harness.resetLayout([p.harness.fileTab({ id: TAB, path: PATH, content: DISK, saved: DISK, mode: "source" })]);
  await settle(p);
  expect(p.tabDocs.pumpBindingOf(tabOf(p)), "no pump holds the tab").toBeNull();
  return p;
}

describe("the copies offered to a pumped tab", () => {
  test("are offered once it has loaded, whatever its classic saved text holds", async () => {
    const p = await livePage();
    tabOf(p).saved = undefined as unknown as string;
    await settle(p);
    const key = plantText({ path: PATH, id: "other", keyGen: 1, text: KEPT });
    storageEvent(p, key, null, localStorage.getItem(key));
    await settle(p);

    expect(offered(p)).toEqual([KEPT]);
  });

  test("are not decided again by a write of its classic saved text", async () => {
    const p = await livePage();
    plantText({ path: PATH, id: "other", keyGen: 1, text: KEPT });
    tabOf(p).saved = "another load's text\n";
    await settle(p);

    expect(offered(p)).toEqual([]);
  });
});

describe("the copies offered to a classic tab", () => {
  test("are decided again by a write of its saved text", async () => {
    const p = await classicPage();
    plantText({ path: PATH, id: "other", keyGen: 1, text: KEPT });
    tabOf(p).saved = "another load's text\n";
    await settle(p);

    expect(offered(p)).toEqual([KEPT]);
  });
});
