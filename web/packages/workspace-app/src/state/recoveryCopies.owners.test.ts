// @vitest-environment jsdom
//
// Which copy ids count as this page's own, and for how long. A tab's lifetime counts its allocator, the copies it retained for itself and the ids it lost as its own only while it lives, so a copy it leaves at its close is offered to the next tab of its path, in this page too, while another open tab's ids stay its own. Ending a tab's lifetime by call does it at once: every name it held is given back and every request withdrawn before its listeners hear that it ended. Lifetimes start only for the tabs the layout holds, so a closed tab's never starts again, while a tab the layout still holds is never left without one. A copy of the side of a question its answer does not keep is no lifetime's own, so this page offers it too.
//
// Each page is loaded through `openPage` over the one jsdom localStorage and one FakeLockManager, with fake timers for the 500 ms debounce.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager } from "../__tests__/fakeLocks";
import { closePages, copyPath, openPage, recoveryKeys, settle, stored, type Page } from "../__tests__/recoveryHarness";
import { copyPathPrefix, parseCopyKey } from "./recoveryCodec";
import type { FileTab } from "./tabs.svelte";

const PATH = "notes/a.md";
const OTHER = "notes/b.md";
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

function lock(id: string): string {
  return `chan:copy:${id}`;
}

function tab(p: Page, id: string): FileTab {
  const t = p.harness.readTab(id);
  if (!t) throw new Error(`no tab ${id}`);
  return t;
}

function copyId(p: Page, id: string): string {
  return p.copies.copyFieldsOf(tab(p, id).tabLifetimeId).copyId!;
}

/// Two dirty tabs in window "a", t1 of PATH and t2 of OTHER, each copy written and proved under its protected key.
async function twoTabs(): Promise<Page> {
  const p = await openPage(manager, "a");
  p.harness.resetLayout([
    p.harness.fileTab({ id: "t1", path: PATH, content: "unsaved one", saved: SAVED }),
    p.harness.fileTab({ id: "t2", path: OTHER, content: "unsaved two", saved: SAVED }),
  ]);
  p.flush();
  await settle(p);
  vi.advanceTimersByTime(500);
  await settle(p);
  return p;
}

describe("own ids", () => {
  test("a closed tab's ids stop counting as this page's own once its lifetime ends, the copy it retained included, while another open tab's stay", async () => {
    const p = await twoTabs();
    const closed = copyId(p, "t1");
    const open = copyId(p, "t2");
    const retained = p.copies.retainCopy(tab(p, "t1"))!;
    const retainedId = parseCopyKey(retained.key)!.id;
    const whileOpen = { allocator: p.copies.isOwnCopyId(closed), retained: p.copies.isOwnCopyId(retainedId) };
    p.harness.resetLayout([tab(p, "t2")]);
    await settle(p);

    expect({
      whileOpen,
      allocator: p.copies.isOwnCopyId(closed),
      retained: p.copies.isOwnCopyId(retainedId),
      open: p.copies.isOwnCopyId(open),
      holder: manager.holder(lock(closed)),
      openHolder: manager.holder(lock(open)),
      kept: [stored(retained.key)?.text, recoveryKeys().filter((k) => k.startsWith(copyPathPrefix(copyPath(PATH)))).length],
    }).toEqual({
      whileOpen: { allocator: true, retained: true },
      allocator: false,
      retained: false,
      open: true,
      holder: null,
      openHolder: "a",
      kept: ["unsaved one", 2],
    });
  });

  test("endTabLifetime gives every name back and withdraws every request at once, drops the lifetime's ids before telling its listeners, and the tracking effect does not start it again once its tab is gone", async () => {
    const p = await twoTabs();
    const lifetime = tab(p, "t1").tabLifetimeId;
    const allocator = copyId(p, "t1");
    const open = copyId(p, "t2");
    let release!: () => void;
    p.faults.late = { names: (n) => n.startsWith("chan:copy:"), until: new Promise<void>((r) => (release = r)) };
    const lease = p.copies.leaseAllocator(lifetime);
    const heard: Array<{ event: string; own: boolean; known: boolean }> = [];
    p.copies.onLifetimeChange((event, l) => {
      if (l === lifetime) heard.push({ event, own: p.copies.isOwnCopyId(allocator), known: p.copies.pageLockManager()!.known(lock(allocator)) });
    });
    p.harness.resetLayout([tab(p, "t2")]);
    p.copies.endTabLifetime(lifetime);
    const atOnce = {
      known: p.copies.pageLockManager()!.known(lock(allocator)),
      leaseKnown: p.copies.pageLockManager()!.known(lock(lease.id)),
      own: p.copies.isOwnCopyId(allocator),
      open: p.copies.isOwnCopyId(open),
      owns: p.copies.ownsName(lifetime, allocator),
    };
    p.copies.endTabLifetime(lifetime);
    release();
    await settle(p);

    expect({
      atOnce,
      heard,
      holder: manager.holder(lock(allocator)),
      leaseHolder: manager.holder(lock(lease.id)),
      waiting: manager.waiting(lock(lease.id)),
      lifetimes: p.copies.lifetimeTabs().map((x) => x.tab.id),
      status: p.copies.copyStatus(lifetime).needed,
      kept: recoveryKeys().filter((k) => k.startsWith(copyPathPrefix(copyPath(PATH)))).map((k) => stored(k)?.text),
    }).toEqual({
      atOnce: { known: false, leaseKnown: false, own: false, open: true, owns: false },
      heard: [{ event: "ended", own: false, known: false }],
      holder: null,
      leaseHolder: null,
      waiting: 0,
      lifetimes: ["t2"],
      status: false,
      kept: ["unsaved one"],
    });
  });
});

describe("a lifetime ended while the layout still holds its tab", () => {
  test("starts afresh for that tab at the next store, under a fresh allocator, so the tab's text is still kept", async () => {
    const p = await twoTabs();
    const lifetime = tab(p, "t1").tabLifetimeId;
    const allocator = copyId(p, "t1");
    p.copies.endTabLifetime(lifetime);
    await settle(p);
    const ended = { tracked: p.copies.lifetimeTabs().map((x) => x.tab.id), holder: manager.holder(lock(allocator)) };
    p.tabs.setTabContentByPerson(tab(p, "t1"), "unsaved again");
    const status = p.copies.storeCopyNow(lifetime);
    await settle(p);
    const fresh = p.copies.copyFieldsOf(lifetime).copyId;

    expect({
      ended,
      tracked: p.copies.lifetimeTabs().map((x) => x.tab.id).sort(),
      fresh: fresh !== null && fresh !== allocator,
      holder: fresh === null ? null : manager.holder(lock(fresh)),
      stored: status.stored,
    }).toEqual({
      ended: { tracked: ["t2"], holder: null },
      tracked: ["t1", "t2"],
      fresh: true,
      holder: "a",
      stored: true,
    });
  });
});

describe("a copy of the side an answer does not keep", () => {
  test("is stored as not-chosen under an immutable key of a fresh id and history, read back, and is no lifetime's own", async () => {
    const p = await twoTabs();
    const t = tab(p, "t1");
    const copy = p.copies.storeAlternative(t, "theirs\n", [{ id: "x", upTo: 2 }])!;
    const parts = parseCopyKey(copy.key)!;
    const value = stored(copy.key)!;
    const own = stored(p.copies.copyFieldsOf(t.tabLifetimeId).storageKey!)!;

    expect({
      readBack: localStorage.getItem(copy.key) === copy.value,
      gen: parts.gen,
      fresh: parts.id !== copyId(p, "t1"),
      kind: value.kind,
      lock: value.lock,
      text: value.text,
      lineage: value.lineage,
      history: value.history !== own.history,
      own: p.copies.isOwnCopyId(parts.id),
      owned: p.copies.ownedByThisPage(copy.key),
    }).toEqual({
      readBack: true, gen: 1, fresh: true, kind: "not-chosen", lock: false, text: "theirs\n", lineage: [{ id: "x", upTo: 2 }], history: true, own: false, owned: false,
    });
  });

  test("is null with nothing left stored when storage refuses it", async () => {
    const p = await twoTabs();
    const before = recoveryKeys();
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new DOMException("full", "QuotaExceededError");
    });

    expect({ copy: p.copies.storeAlternative(tab(p, "t1"), "theirs\n", []), keys: recoveryKeys() }).toEqual({ copy: null, keys: before });
  });
});
