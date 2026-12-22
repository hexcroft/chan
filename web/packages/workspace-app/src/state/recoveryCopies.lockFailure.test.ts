// @vitest-environment jsdom
//
// The registry's requests for names when the lock manager fails in the middle of a tab's life. The page asks the manager nothing more, so a request it still has out for a name another window holds is withdrawn then: left in the queue, it would be granted in its turn to a page that only gives the name back, ahead of every window that asked after it.
//
// The page is loaded through `openPage` over the one jsdom localStorage and one FakeLockManager.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, focus, holdName, openPage, settle, type Page } from "../__tests__/recoveryHarness";

const PATH = "notes/a.md";
const LOCK = "chan:copy:z";

let manager: FakeLockManager;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
  vi.useFakeTimers();
  vi.spyOn(console, "warn").mockImplementation(() => {});
});

afterEach(() => {
  closePages();
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

/// The page's lock manager throws at its next request, which the wake check a focus runs makes.
async function failManager(p: Page): Promise<void> {
  p.faults.request = "throw";
  focus(p);
  await settle(p);
}

describe("a lock manager that fails while a tab waits for a name another window holds", () => {
  test("withdraws the tab's request: the name goes from that window to the next that asked, and this page is never granted it", async () => {
    const p = await openPage(manager, "a");
    p.harness.resetLayout([p.harness.fileTab({ id: "t1", path: PATH, content: "saved\n", saved: "saved\n" })]);
    await settle(p);
    const lifetime = p.harness.readTab("t1")!.tabLifetimeId;
    holdName(manager, "o", LOCK);
    let told = 0;
    p.copies.wantName(lifetime, "z", () => void (told += 1));
    await settle(p);
    const waiting = { queued: manager.waiting(LOCK), holder: manager.holder(LOCK), suspended: p.copies.copyStatus(lifetime).suspended };
    await failManager(p);
    const failed = { failedMidLife: p.copies.failedMidLife(), queued: manager.waiting(LOCK), holder: manager.holder(LOCK) };
    // Another window asks for the name, and the window that held it goes.
    holdName(manager, "n", LOCK);
    manager.kill("o");
    const next = manager.holder(LOCK);
    await settle(p);

    expect({ waiting, failed, next, after: { holder: manager.holder(LOCK), told, suspended: p.copies.copyStatus(lifetime).suspended } }).toEqual({
      waiting: { queued: 1, holder: "o", suspended: true },
      failed: { failedMidLife: true, queued: 0, holder: "o" },
      next: "n",
      after: { holder: "n", told: 0, suspended: false },
    });
  });
});
