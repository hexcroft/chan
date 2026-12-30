// @vitest-environment jsdom
//
// The offers of a tab whose load installed nothing: its read found no file, and no copy at its path could be restored into it, so it reads missing holding only the empty placeholder its open gave it. That placeholder is no load's text: an empty copy at the path is not equal to it, so an empty loose copy is offered rather than hidden, and a claimed empty copy with nothing to recover is kept and offered rather than deleted. A tab whose read found an empty file still hides an equal empty loose copy, and a nonempty copy, a refused claim of a full copy in a fresh window and a text copy that no load can follow from are each offered and restored as before.
//
// Each page is loaded through `openPage` with pumped loads on: the real tab, registry, offers, sync module and pump over one FakeLockManager and the jsdom localStorage. The copies are planted before the load, as earlier page loads left them.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { DISK, fileAnswer, PATH, queuedCopy, TAB, tabOf } from "../__tests__/pumpedPage";
import { closePages, holdName, openPage, plantReplica, plantText, settle, type Page } from "../__tests__/recoveryHarness";
import type { CopyOffer } from "./recoveryOffers.svelte";

const A = PATH;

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

/// A page of window "b" with replica sync on and a tab of A that is opening, as an open makes one: nothing read yet.
async function opening(): Promise<Page> {
  const p = await openPage(manager, "b", { sync: true });
  p.harness.resetLayout([p.harness.fileTab({ id: TAB, path: A, content: "", saved: "", savedMtime: null, savedMtimeNs: null, loading: true, mode: "source" })]);
  await settle(p);
  return p;
}

/// Loads the tab from a read that finds no file at A.
async function load404(p: Page): Promise<void> {
  vi.spyOn(p.client.api, "readStream").mockRejectedValue(new p.client.ApiError(404, "not found"));
  await p.tabs.reloadTabFromDisk(TAB);
  await settle(p);
}

function offers(p: Page): readonly CopyOffer[] {
  return p.offers.copyOffers(tabOf(p).tabLifetimeId);
}

function offered(p: Page): string[] {
  return offers(p).map((o) => o.text);
}

function missing(p: Page): boolean {
  return tabOf(p).fileMissing !== null;
}

/// The person's Restore of the tab's first offer, the text put in as the tab puts it (`keepTabText`); answers how it ended and what the tab then shows.
async function restoreFirst(p: Page): Promise<{ answer: string; content: string }> {
  const offer = offers(p)[0]!;
  const answer = await p.offers.restoreCopyOffer(tabOf(p).tabLifetimeId, offer, () => p.tabs.keepTabText(tabOf(p), offer.text) === "applied");
  await settle(p);
  return { answer, content: tabOf(p).content };
}

describe("a missing tab whose load installed nothing", () => {
  test("is offered an empty loose copy of its path", async () => {
    plantText({ path: A, id: "e", keyGen: 1, text: "" });
    const p = await opening();
    await load404(p);

    expect({ missing: missing(p), offered: offered(p) }).toEqual({ missing: true, offered: [""] });
  });

  test("claims an empty copy with nothing to recover, keeps it stored and offers it", async () => {
    const key = plantText({ path: A, id: "e", keyGen: null, text: "" });
    const raw = localStorage.getItem(key);
    const p = await opening();
    await load404(p);

    expect({ missing: missing(p), holder: manager.holder(name("e")), kept: localStorage.getItem(key) === raw, offered: offered(p) }).toEqual({
      missing: true,
      holder: "b",
      kept: true,
      offered: [""],
    });
  });

  // Control: a copy with text is offered and restored as before.
  test("is offered a nonempty loose copy, and Restore puts its text in", async () => {
    plantText({ path: A, id: "n", keyGen: 1, text: "kept\n" });
    const p = await opening();
    await load404(p);
    const seen = { missing: missing(p), offered: offered(p) };

    expect({ ...seen, restored: await restoreFirst(p) }).toEqual({
      missing: true,
      offered: ["kept\n"],
      restored: { answer: "applied", content: "kept\n" },
    });
  });

  // Control: in a fresh window, a cold load whose claim another window refuses installs nothing; the copy is offered once that window goes.
  test("in a fresh window, after a claim another window refused: offered the full copy once that window goes, and Restore puts its text in", async () => {
    plantReplica({ path: A, id: "x", copy: queuedCopy("x"), lineage: [{ id: "x", upTo: 1 }] });
    holdName(manager, "w", name("x"));
    const p = await opening();
    await load404(p);
    const before = { missing: missing(p), hub: p.tabDocs.hubFor(TAB) !== undefined, offered: offered(p) };
    manager.kill("w");
    await settle(p);
    const after = offered(p);

    expect({ before, after, restored: await restoreFirst(p) }).toEqual({
      before: { missing: true, hub: false, offered: [] },
      after: [`X${DISK}`],
      restored: { answer: "applied", content: `X${DISK}` },
    });
  });

  // Control: a text copy names no history a load can follow, so the tab reads missing with that copy offered.
  test("at a path holding only a nonempty text copy: offered that copy, and Restore puts its text in", async () => {
    plantText({ path: A, id: "t", keyGen: null, text: `X${DISK}`, lineage: [{ id: "t", upTo: 1 }] });
    const p = await opening();
    await load404(p);
    const seen = { missing: missing(p), hub: p.tabDocs.hubFor(TAB) !== undefined, offered: offered(p) };

    expect({ ...seen, restored: await restoreFirst(p) }).toEqual({
      missing: true,
      hub: false,
      offered: [`X${DISK}`],
      restored: { answer: "applied", content: `X${DISK}` },
    });
  });
});

describe("a tab whose read found an empty file", () => {
  // Control: a real empty read is the loaded text an equal empty copy says nothing beyond.
  test("hides an equal empty loose copy", async () => {
    plantText({ path: A, id: "e", keyGen: 1, text: "" });
    const p = await opening();
    vi.spyOn(p.client.api, "readStream").mockResolvedValue(fileAnswer(""));
    await p.tabs.reloadTabFromDisk(TAB);
    await settle(p);

    expect({ missing: missing(p), content: tabOf(p).content, offered: offered(p) }).toEqual({ missing: false, content: "", offered: [] });
  });
});
