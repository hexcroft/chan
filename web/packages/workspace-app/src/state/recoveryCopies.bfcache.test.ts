// @vitest-environment jsdom
//
// The recovery-copy registry across a back/forward cache round trip whose lock snapshot hides the page's own locks, as WebKit's does: after `pageshow` with `persisted: true` its `navigator.locks.query()` answers empty held and pending lists while the page still holds its locks, and another `ifAvailable` request for them is refused. A proved copy keeps its id, its protected key and its lock across that trip. A lock the page really lost still reads lost: one the browser let go, took back or another window stole, and one another window took once the browser let every lock of the page go.
//
// Each page is loaded through `openPage` over the one jsdom localStorage and one FakeLockManager, with fake timers for the 500 ms debounce.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, copyPath, holdName, openPage, pagehide, pageshow, recoveryKeys, settle, stored, type Page } from "../__tests__/recoveryHarness";
import { copyPathPrefix, parseCopyKey } from "./recoveryCodec";

const PATH = "notes/a.md";
const SAVED = "saved\n";

let manager: FakeLockManager;

beforeEach(() => {
  manager = new FakeLockManager();
  localStorage.clear();
  vi.useFakeTimers();
});

afterEach(() => {
  closePages();
  vi.useRealTimers();
  vi.restoreAllMocks();
  localStorage.clear();
});

function lifeOf(p: Page): string {
  const t = p.harness.readTab("t1");
  if (!t) throw new Error("no tab t1");
  return t.tabLifetimeId;
}

/// The person's edit of the tab's whole text.
function type(p: Page, text: string): void {
  const t = p.harness.readTab("t1");
  if (!t) throw new Error("no tab t1");
  p.tabs.setTabContentByPerson(t, text);
  p.flush();
}

/// The one key of PATH whose copy holds `text`.
function keyHolding(text: string): string {
  const prefix = copyPathPrefix(copyPath(PATH));
  const found = recoveryKeys().filter((k) => k.startsWith(prefix) && stored(k)?.text === text);
  if (found.length !== 1) throw new Error(`${found.length} keys hold ${JSON.stringify(text)}`);
  return found[0]!;
}

function idOf(key: string): string {
  return parseCopyKey(key)!.id;
}

function isProtected(key: string): boolean {
  return parseCopyKey(key)?.gen === null;
}

/// A dirty tab of PATH in window "a", its copy written and proved under its protected key.
async function proved(): Promise<{ p: Page; key: string }> {
  const p = await openPage(manager, "a");
  p.harness.resetLayout([p.harness.fileTab({ id: "t1", path: PATH, content: "unsaved one", saved: SAVED })]);
  p.flush();
  await settle(p);
  vi.advanceTimersByTime(500);
  await settle(p);
  return { p, key: keyHolding("unsaved one") };
}

/// The tab's next edit, stored at once, and where it went.
function storeEdit(p: Page, text: string) {
  type(p, text);
  const now = p.copies.storeCopyNow(lifeOf(p));
  const key = keyHolding(text);
  return { key, id: idOf(key), protected: isProtected(key), stored: now.stored, proved: now.proved, failure: now.failure };
}

describe("a back/forward cache round trip whose snapshot hides the page's locks", () => {
  test("a proved copy keeps its id, its protected key and its lock, and the next edit is proved under the same id", async () => {
    const { p, key } = await proved();
    const id = idOf(key);
    pagehide(p, true);
    manager.hideFromQuery("a");
    pageshow(p, true);
    await settle(p);
    const woken = { armed: p.copies.doubtArmed(), lockFree: p.copies.lockFree(), holder: manager.holder(`chan:copy:${id}`) };
    const next = storeEdit(p, "typed after the wake");

    expect({ woken, next, holder: manager.holder(`chan:copy:${id}`) }).toEqual({
      woken: { armed: false, lockFree: false, holder: "a" },
      next: { key, id, protected: true, stored: true, proved: true, failure: null },
      holder: "a",
    });
  });

  // A lock let go with no word to the page ends no grant of the page's, so only the wake check's probe, granted, can read it lost; one taken back or stolen also ends the page's grant with an `AbortError`.
  test.each([
    ["the browser lets go with no word to the page", (id: string) => manager.release(`chan:copy:${id}`)],
    ["the browser takes it back", () => manager.evict("a")],
    ["another window steals it", (id: string) => {
      manager.client("w").request(`chan:copy:${id}`, { steal: true }, () => new Promise<void>(() => {})).catch(() => {});
    }],
  ])("a copy lock %s while the page slept reads lost, and the next edit goes under a fresh protected id", async (_how, lose) => {
    const { p, key } = await proved();
    const id = idOf(key);
    pagehide(p, true);
    manager.hideFromQuery("a");
    lose(id);
    pageshow(p, true);
    await settle(p);
    const next = storeEdit(p, "typed after the wake");

    expect({ fresh: next.id !== id, protected: next.protected, holder: manager.holder(`chan:copy:${next.id}`), stored: next.stored, lockFree: p.copies.lockFree(), failedMidLife: p.copies.failedMidLife() }).toEqual({
      fresh: true, protected: true, holder: "a", stored: true, lockFree: false, failedMidLife: false,
    });
  });

  test("with the snapshot answering, a copy lock another window took once the browser let every lock of the sleeping page go reads lost", async () => {
    const { p, key } = await proved();
    const id = idOf(key);
    pagehide(p, true);
    manager.releaseAll("a");
    holdName(manager, "w", `chan:copy:${id}`);
    pageshow(p, true);
    await settle(p);
    const next = storeEdit(p, "typed after the wake");

    expect({ fresh: next.id !== id, protected: next.protected, lost: manager.holder(`chan:copy:${id}`), holder: manager.holder(`chan:copy:${next.id}`), lostKept: stored(key)?.text }).toEqual({
      fresh: true, protected: true, lost: "w", holder: "a", lostKept: "unsaved one",
    });
  });
});
